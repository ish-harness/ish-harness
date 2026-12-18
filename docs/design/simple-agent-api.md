# Design proposal: a simple API, generated from the Rust core

Status: proposal for review. Nothing here is implemented.
Target release: 0.2.0 (see [Migration and versioning](#10-migration-and-versioning)).

## 1. Problem

Since 0.1.4 every SDK is generated, identical in all six languages, and has zero hand-written code. The price was readability.
The smallest agent with one tool needs eight symbols and two wrappers:

```python
from ish import AgentHandlers, AgentRunRequest, ClientOptions, HostTool, IshClient, ModelConfig, ToolDescriptor, ToolHandler

def weather(name, arguments, cancellation):
    return f"Sunny in {arguments['city']}"

client = IshClient.open(ClientOptions())
response = client.agent_run(
    AgentRunRequest(
        agent_name="assistant",
        model=ModelConfig.from_name("gpt-4o-mini"),
        system_prompt="Be concise.",
        user_prompt="What's the weather in Oslo?",
    ),
    AgentHandlers(tools=[HostTool(
        descriptor=ToolDescriptor(name="weather", description="Current weather for a city.",
                                  parameters={"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}),
        handler=ToolHandler.blocking(weather),
    )]),
)
print(response.content)
client.close()
```

The rest of the surface has the same shape. Every one of the 357 facade methods takes one request object and returns one
response object, so reading a context entry is `context.get(ContextGetRequest(key="plan")).entry`, and every handle object
needs a client: `ContextStore.create(client, ContextCreateRequest())`.

The hand-written 0.1.0 Python API was much shorter (`Agent(name=..., instructions=..., model=..., tools=[tool(fn)])`,
`await agent.run(prompt)`, `Context()`), but it was Python-only and decided things in Python. The 0.1.8 benchmark ports show
the cost of today's form: every adapter re-implements a `tool(fn)` helper, opens and closes a client, and creates a
`ContextStore` by hand.

This proposal makes the whole surface short with the 0.1.8 rules intact: **Rust decides, the generator writes all six SDKs,
no hand-written SDK code, one surface in every language, no compatibility shims.**

## 2. Target

```python
from ish import Agent, Tool

def get_weather(arguments, cancellation):
    return f"It is 72°F and sunny in {arguments['city']}."

agent = Agent(
    model="openai:gpt-4o",
    instructions="You are a helpful assistant.",
    tools=[Tool("get_weather", "Get the current weather for a given city.", {"city": "string"}, get_weather)],
)
print(agent.run("What's the weather in Atlanta?").content)
```

```python
from ish import Context, Memory, Skills

context = Context()
context.set("plan", {"steps": 3})
entry = context.get("plan")

memory = Memory()
memory.store("policy", "All pull requests need a review.")

skills = Skills()
skills.add_search_path("./skills")
```

No client, no request or options objects, no handler wrappers, and the same structure in all six languages.

## 3. The rules

Seven rules produce that surface. Each one is decided once, in Rust or in the language-neutral spec, and emitted identically
by every language emitter. Every language difference they rely on is already a row of the host-ergonomics table in
`sdks/README.md`, except the one named in rule 6.

| # | Rule | Replaces |
|---|---|---|
| 1 | **Default client.** Rust creates one process-wide client on first use. Every constructor that takes a client takes it as an optional last parameter; without it, the default client is used. `IshClient` remains for isolation (tests, a separate native library, separate storage). | `IshClient.open(ClientOptions())` in every program |
| 2 | **Stateless things are values.** A thing that holds no Rust state is a generated value type with methods, built like any other generated type. `Agent` is one. It has no handle and no `close`. | `AgentRunRequest` + `client.agent_run(...)` |
| 3 | **Stateful things are objects with short names.** A thing that holds Rust state (a handle) is a facade object named by its noun: `Context`, `Memory`, `Skills`, `Sandbox`. | `ContextStore.create(client, ContextCreateRequest())` |
| 4 | **Required members are parameters.** A method's parameters are its request's required members, in Rust's `required_order` (the handle and constructor-filled members excluded), followed by one optional parameter: the request type itself, for the optional members. The SDK sends `[request, {required members}]` and Rust merges them with the existing `agent.request.layer` rules. Order: required members, the method's other required parameters (`handlers`), the optional request, the other optional parameters (`cancellation`). A required member named `request` is escaped as `request_` (4 methods), as the existing escaping row does for keywords. | `context.set(ContextSetRequest(key=..., value=...))` |
| 5 | **Single-member results are returned bare.** When a response has exactly one member, the method returns that member. Otherwise it returns the whole response. An acknowledgement returns nothing (unchanged). | `context.get(...).entry` |
| 6 | **Tools are values.** `Tool(name, description, parameters, function)` and `AsyncTool(...)`. The function receives `(arguments, cancellation)`. `parameters` may use a short form that Rust expands into JSON Schema. | `HostTool(descriptor=ToolDescriptor(...), handler=ToolHandler.blocking(...))` |
| 7 | **Common strings are members.** A setting that is usually one string is a string member (`model="openai:gpt-4o"`, `skills="./skills"`). The full form is a separate member (`model_config`). Rust parses and validates the string. | `ModelConfig.from_name(...)`, a separate `SkillCatalog` |

Rule 6 is the only one that needs a new host-ergonomics row; see [section 5.3](#53-tool-and-asynctool).

How much of the surface rules 4 and 5 touch, measured on the 0.1.8 description:

| | Facade methods |
|---|---|
| Total | 357 |
| Take no required member (call with no arguments, or with the optional request) | 180 |
| Take 1 required member | 119 |
| Take 2 to 4 required members | 58 |
| Return a single-member response (returned bare under rule 5) | 199 |
| Return a multi-member response (unchanged) | 118 |
| Acknowledgement (unchanged) | 38 |

## 4. `Agent` as a value

### 4.1 Definition

`Agent` is a generated value type. Its members are the definition of an agent run: everything in today's
`AgentRunRequest` except the per-run members. It has two methods, `run` and `stream`, plus their async forms. Each run sends
the agent's members and the prompt through the existing `agent.run` operation. The agent holds nothing in Rust, so there is
nothing to close.

```python
@dataclass(kw_only=True)
class Agent:
    name: str | None = None
    model: str | None = None                  # "openai:gpt-4o", "gpt-4o", ...: Rust resolves the provider
    model_config: ModelConfig | None = None   # the full form; Rust refuses an agent that sets both
    instructions: str | None = None
    tools: list[Tool] = []                    # Tool and AsyncTool values
    subagents: list[Subagent] = []
    workflows: list[Tool] = []
    model_handler: ModelHandler | None = None # a host-served model (tests, local models)
    context: Context | None = None            # the object; sent as its handle
    skills: Skills | str | list[str] | None   # see rule 7 and 4.5
    max_turns: int | None = None
    ...                                       # every other definition member of today's AgentRunRequest
    client: IshClient | None = None           # rule 1; host-side only, never sent

    def run(self, prompt: str, request: AgentRunRequest | None = None,
            cancellation: Cancellation | None = None) -> AgentRunResponse
    def stream(self, prompt: str, request: AgentRunRequest | None = None,
               cancellation: Cancellation | None = None) -> AgentStream
    async def run_async(...) -> AgentRunResponse
    async def stream_async(...) -> AgentStream
    def validate(self) -> None                # optional early check (agent.options.validate)
```

`skills: Skills | str | list[str]` is written here as a union for brevity. In the schema it is two members, `skills`
(the object) and `skill_paths` (strings), following rule 7, because Go, Java and Rust cannot express the union.

### 4.2 In all six languages

**Python**

```python
agent = Agent(
    model="openai:gpt-4o",
    instructions="You are a helpful assistant.",
    tools=[Tool("get_weather", "Get the current weather for a given city.", {"city": "string"}, get_weather)],
)
print(agent.run("What's the weather in Atlanta?").content)
```

**TypeScript**

```ts
const agent = new Agent({
  model: "openai:gpt-4o",
  instructions: "You are a helpful assistant.",
  tools: [new Tool("get_weather", "Get the current weather for a given city.", { city: "string" }, getWeather)],
});
console.log(agent.run("What's the weather in Atlanta?").content);
```

**Go**

```go
agent := ish.Agent{
    Model:        ish.Ptr("openai:gpt-4o"),
    Instructions: ish.Ptr("You are a helpful assistant."),
    Tools:        []ish.Tool{ish.NewTool("get_weather", "Get the current weather for a given city.", map[string]any{"city": "string"}, getWeather)},
}
result, err := agent.Run("What's the weather in Atlanta?", nil, nil)
```

**C#**

```csharp
var agent = new Agent {
    Model = "openai:gpt-4o",
    Instructions = "You are a helpful assistant.",
    Tools = [new Tool("get_weather", "Get the current weather for a given city.", Json.Of(new { city = "string" }), GetWeather)],
};
Console.WriteLine(agent.Run("What's the weather in Atlanta?").Content);
```

**Java**

```java
var agent = new Agent()
    .withModel("openai:gpt-4o")
    .withInstructions("You are a helpful assistant.")
    .withTools(List.of(new Tool("get_weather", "Get the current weather for a given city.", Json.of(Map.of("city", "string")), Weather::getWeather)));
System.out.println(agent.run("What's the weather in Atlanta?").getContent());
```

**Rust** (`crates/ish-harness`)

```rust
let agent = Agent {
    model: Some("openai:gpt-4o".into()),
    instructions: Some("You are a helpful assistant.".into()),
    tools: vec![Tool::new("get_weather", "Get the current weather for a given city.", json!({"city": "string"}), get_weather)],
    ..Default::default()
};
println!("{}", agent.run("What's the weather in Atlanta?", None, None)?.content);
```

The structure is the same in every language. The differences are existing host-ergonomics rows: name spelling, member
access, construction syntax and optional parameters. `Json.Of` / `Json.of` stand for the JSON constructor the C# and Java
SDKs already expose for an untyped member; `ish.Ptr` is a new generated generic in the Go SDK (every Go example defines its
own `ptr` today).

### 4.3 Run, async and stream

| | Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|---|
| run | `run(prompt, request=None, cancellation=None)` | `run(prompt, request?, cancellation?)` | `Run(prompt, request, cancellation)` | `Run(prompt, request = default, cancellation = default)` | `run(prompt)` … `run(prompt, request, cancel)` | `run(prompt, request, cancel)` |
| async | `await run_async(...)` | `await runAsync(...)` | `RunAsync(...).Wait()` | `await RunAsync(...)` | `runAsync(...)` → `CompletableFuture` | `run_async(...).await` |
| stream | `stream(...)` → `AgentStream` | same | same | same | same | same |

`run` returns the existing `AgentRunResponse` and `stream` the existing `AgentStream`. Results, events, errors and
cancellation are unchanged.

### 4.4 Per-run overrides and multi-turn

The optional second argument of `run` is today's `AgentRunRequest`, following rule 4. Anything it sets overrides the agent
for that run only. Rust merges `[agent, request, {prompt}]` with the `agent.request.layer` rules: a present member wins, and
arrays and objects replace as a whole.

```python
first = agent.run("Plan a trip to Oslo.")
second = agent.run("Make it two days shorter.", AgentRunRequest(history=first.history, max_turns=4))
```

Because `Agent` is a value, a variant is a copy with one member changed (`dataclasses.replace(agent, max_turns=4)` in
Python, `{ ...agent, maxTurns: 4 }` in TypeScript, `with` expressions in C#, and so on per the construction-syntax row).

An agent does not remember the conversation between runs. Multi-turn passes `history`, or uses the existing `session_id`
with persistence for durable conversations.

### 4.5 Context, skills and model configuration

```python
context = Context()                        # the 0.1.0 blackboard, now a Rust handle on the default client
agent = Agent(model="openai:gpt-4o", context=context, skills="./skills")

full = Agent(model_config=ModelConfig(provider=ProviderKind.OPENAI_RESPONSES, name="gpt-5", base_url=endpoint,
                                      api_key=key, timeout=180.0, retry_attempts=0, max_output_tokens=8192))
```

- `context` and `skills` take the objects, and are sent as `context_handle` and `skill_catalog_handle`. The agent borrows
  them: it never closes them.
- `skills="./skills"` (or a list of paths) is the new `skill_paths` member. Rust builds a catalog for the run and releases
  it when the run ends.

## 5. Tools

### 5.1 Definition

```python
@dataclass(kw_only=True)
class Tool:
    name: str
    description: str
    parameters: Any                      # JSON Schema, or the short form of 5.2
    run: Callable[[Any, Cancellation], Any]
    read_only: bool | None = None
    mutates: bool | None = None
    requires_approval: bool | None = None
    ...                                  # every other member of ToolDescriptor
    asynchronous: bool                   # read-only: False for Tool, True for AsyncTool

class AsyncTool(Tool):                   # run returns an awaitable
    run: Callable[[Any, Cancellation], Awaitable[Any]]
```

The four required members are positional constructor parameters (rule 4). The optional ones are set the way each language
sets members of a generated type:

| Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|
| `Tool(n, d, p, f, read_only=True)` | `new Tool(n, d, p, f, { read_only: true })` | `t := ish.NewTool(n, d, p, f); t.ReadOnly = ish.Ptr(true)` | `new Tool(n, d, p, f) { ReadOnly = true }` | `new Tool(n, d, p, f).withReadOnly(true)` | `Tool { read_only: Some(true), ..Tool::new(n, d, p, f) }` |

`Tool` is the blocking form and the default: it works under both `run` and `run_async`. `AsyncTool` works under `run_async`;
a blocking `run` with an `AsyncTool` fails with Rust's existing `async_handler_in_sync_call` error.

The function receives `(arguments, cancellation)`. Today's `ToolHandler` receives `(name, arguments, cancellation)`; the
name is redundant for a function bound to one tool, and dropping it is mechanical generated glue.

### 5.2 The parameter short form

`parameters` is plain JSON. Rust normalises it wherever a tool descriptor enters Rust:

- If the object has `"type": "object"` at its top level, it is JSON Schema and is kept unchanged (today's behaviour).
- Otherwise each member is one parameter. Its value is either a type name (`"string"`, `"integer"`, `"number"`,
  `"boolean"`, `"array"`, `"object"`), required unless it ends with `?`, or a JSON Schema fragment for that one parameter:

  ```python
  {"city": "string", "days": "integer?", "unit": {"type": "string", "enum": ["C", "F"], "description": "Temperature unit"}}
  ```

- Rust writes `{"type": "object", "properties": ..., "required": [...]}` in declaration order, and refuses an unknown type
  name with a catalogue error.

The rule lives in Rust (reusing the parameter-to-schema code behind `tool.schema_from_signature`), so all six SDKs send the
same bytes and get the same schema. The 0.1.8 benchmark adapters' schemas ("string parameters, all required") become
`{p: "string" for p in params}`, byte-identical on the wire.

### 5.3 `Tool` and `AsyncTool`

Python, TypeScript, C# and Java express `AsyncTool` as a subclass of `Tool`. Go and Rust have no subclasses: there,
`NewAsyncTool(...)` / `AsyncTool::new(...)` return a `Tool`. This needs one new row:

| Area | Python | TypeScript | Go | C# | Java | Rust | Identical underneath |
|---|---|---|---|---|---|---|---|
| Tool kinds | `class AsyncTool(Tool)` | `class AsyncTool extends Tool` | `NewAsyncTool(...)` returns `Tool` | `sealed class AsyncTool : Tool` | `final class AsyncTool extends Tool` | `AsyncTool::new(...)` returns `Tool` | One `Tool` value whose function is blocking or asynchronous; `tool.asynchronous` tells them apart in every SDK; the same wire bytes and the same refusal |

Code should read `tool.asynchronous`, not test the type, because a type test has no Go or Rust equivalent. `Subagent` and
`AsyncSubagent` follow the same pattern over `HostSubagentDescriptor`.

## 6. The same rules across the whole surface

### 6.1 Before and after

The complete list, every facade method and constructor of 0.1.8 with what it becomes, is generated in
[simple-api-before-after.md](simple-api-before-after.md). The most common calls:

| Today (0.1.8) | Proposed |
|---|---|
| `client = IshClient.open(ClientOptions())` | nothing (rule 1), or `IshClient.open()` when isolation is wanted |
| `ContextStore.create(client, ContextCreateRequest())` | `Context()` |
| `context.set(ContextSetRequest(key="plan", value=v))` | `context.set("plan", v)` |
| `context.set(ContextSetRequest(key="plan", value=v, author="me"))` | `context.set("plan", v, ContextSetRequest(author="me"))` |
| `context.get(ContextGetRequest(key="plan")).entry` | `context.get("plan")` |
| `context.list(ContextListRequest()).entries` | `context.list()` |
| `MemoryStore.create(client, MemoryCreateRequest())` | `Memory()` |
| `memory.store(MemoryStoreRequest(key="k", content="c"))` | `memory.store("k", "c")` |
| `memory.get(MemoryGetRequest(key="k")).value` | `memory.get("k")` |
| `SkillCatalog.create(client, SkillsCreateRequest())` | `Skills()` |
| `skills.activate(SkillsActivateRequest(name="data-analyst"))` | `skills.activate("data-analyst")` (multi-member response, unchanged) |
| `Sandbox.create(client, SandboxCreateRequest(root_dir="/w"))` | `Sandbox(SandboxCreateRequest(root_dir="/w"))` |
| `sandbox.read_file(SandboxReadFileRequest(path="a.txt")).output` | `sandbox.read_file("a.txt")` |
| `sandbox.execute(SandboxExecuteRequest(command="ls")).output` | `sandbox.execute("ls")` |
| `client.agent_run(AgentRunRequest(...), AgentHandlers(...))` | `Agent(...).run(prompt)` |

The same calls in the other languages follow the same rules; for example `context.Get("plan")` in Go and C#,
`context.get("plan")` in Java, TypeScript and Rust.

### 6.2 Constructors

Every facade with a creator operation (35 of the 52) gets one constructor shape in every SDK:

```
X(required creator members..., request?: XCreateRequest, client?: IshClient)
```

| Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|
| `Context()`, `Context(client=c)` | `new Context()`, `new Context(undefined, c)` | `ish.NewContext(nil, nil)` | `new Context()`, `new Context(client: c)` | `new Context()`, `new Context(null, c)` | `Context::new(None, None)?` |

Facades that borrow or wrap a handle (`ProgressiveContext`, `DurableWorkflow`, `TransactionalSideEffect`, …) keep their
existing borrow and wrap constructors, with the client optional in the same way.

Closing is unchanged: `close()` and the language's cleanup syntax, with the finalizer row as the fallback. An object made on
the default client is closed like any other; the default client itself lives until the process exits.

### 6.3 Names

A facade is named by its noun. Suffixes that only say "this is a class" (`Store`, `Catalog`, `Manager`, `Checker`) go,
where the noun alone is clear and does not collide with a common type in any of the six languages.

| Today | Proposed | Reason |
|---|---|---|
| `ContextStore` | `Context` | the 0.1.0 name |
| `MemoryStore` | `Memory` | |
| `SkillCatalog` | `Skills` | |
| `PersistenceStore` | `Persistence` | |
| `PermissionsManager` | `Permissions` | |
| `GuardrailChecker` | `Guardrail` | |
| `DocumentIndex`, `Sandbox`, `EventBus`, `Plan`, `Scratchpad`, `ObjectTable`, `BlobTable`, `BM25Index`, `McpClient`, `McpServer`, … | unchanged | already a noun |
| `EvaluationClient`, `DecisionsClient`, `SecurityClient` | unchanged | `Evaluation`, `Decisions`, `Security` are too vague; see [Q2](#q2-how-far-should-the-renames-go) |
| `IshClient` | unchanged | `Client` collides with common types in C#, Java, TypeScript and Rust |

Request and response type names (`ContextSetRequest`, …) stay: they come from the operation names, and rule 4 means users
see them only for optional members.

### 6.4 What stays as the low-level layer

`IshClient` keeps all 477 methods, each taking one request object (and handlers where it does today). `AgentRunRequest`,
`AgentHandlers`, `HostTool`, `ToolDescriptor`, `ToolHandler` and the handler types stay public. They are what the simple
layer is generated over, the way to reach handlers `Agent` does not carry (`stream`, `lifecycle`, `policy_decision`,
`tool_stages`, `host_persistence`, `draft_model`), and what conformance cases and generated harnesses use. Docs present
them under "Advanced: the request API" instead of in the quick start.

`Agent.run(prompt, request, cancellation)` is by construction the same Rust call as
`client.agent_run(AgentRunRequest(...agent members..., user_prompt=prompt), AgentHandlers(tools=[...]), cancellation)`.
A conformance case checks that the two send the same bytes.

## 7. What the Rust core adds or changes

All of it is in `crates/ish-core` and its published schemas; the generator only reads it.

| Change | Detail |
|---|---|
| Default client | A new C ABI entry point that returns the process-wide client, creating it on first use with default options. Every SDK's kernel calls it when a constructor is given no client. |
| `Agent` schema | A Rust struct for the agent definition, flattened into `AgentRunRequest` with serde so the two member lists cannot drift. Per-run members stay only in `AgentRunRequest`: `user_prompt`, `history`, `approved_actions`, `resume_checkpoint`, `checkpoint_run_id`, `stream_handle`, `trace_id`, `trace_context`. |
| Alias removal | `agent_name` becomes `name`; `system_prompt` and `instructions` become `instructions` only. This is a wire change for `AgentRunRequest` too; no alias is kept. |
| `model` as a string | `Agent.model` is a string parsed by `model.provider.resolve` (`provider:` prefix or name plus `base_url`); `model_config` is the full `ModelConfig`; Rust refuses both. |
| `skill_paths` | Rust builds a catalog from the paths for the run and releases it at the end. |
| Parameter short form | Normalised wherever a tool descriptor enters Rust (`agent.run`, `agent.stream.open`, `tool.from_descriptors`). |
| `x-ish-handle` annotation | On `context_handle`, `skill_catalog_handle`, `persistence_handle` and every other handle-carrying member, naming its handle kind, so the generator types the member as the facade. |
| `x-ish-host` annotation | Marks host-side members that are never sent (`client`, `tools`' functions). |
| Required-member audit | Rule 4 makes `required_order` part of the public API. Members that are needed in practice but optional in the schema get fixed (for example `skills.add_search_path` `path`, `sandbox.write_file` `content`). After that, reordering required members changes the parameter order in all six SDKs, which the API locks show. |
| Single-member results | Rule 5 reads the response schema; no Rust change beyond the audit, but adding a second member to a single-member response changes that method's return type in all six SDKs, which the API locks show. |

No new operation is needed for `Agent`: it uses `agent.run`, `agent.stream.*` and `agent.options.validate`, which exist.

## 8. Generator changes

Each change is one rule in the language-neutral description (`sdks/c/abi/facades.json`, `describe/runtime.json`, the
schemas), carried by `describe/build.py` into `api.json`, implemented once in each emitter, and covered by generated tests
that every SDK runs. `glue.json` stays empty.

| Change | Where | Precedent |
|---|---|---|
| Optional client, default client (rule 1) | constructors of every facade; the kernels gain one call to the new entry point | `Java IshClient.open(null)` means default options |
| Value types with methods (rule 2): a type in `describe/runtime.json` with `run`/`stream` methods that send itself plus the prompt to an operation | `Agent` | `ModelConfig.from_name` (a method on a generated type) |
| Required members as parameters (rule 4) | every facade method and creator | the facade `constructor_fields` rule (`DurableWorkflow(workflow_id)`) and the `agent.request.layer` rule |
| Bare single-member results (rule 5) | every facade method | replaces the current facade rule "a facade method never returns a field of the response" |
| Handle-typed members (`x-ish-handle`) | `Agent.context`, `Agent.skills`, and every request member carrying a handle | `constructor_handle_fields` already maps `persistence_handle` to `persistence` |
| `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent` value types (rule 6) | `describe/runtime.json` `agent_handlers` | `ToolHandler.blocking` / `asynchronous`, `HostTool` |
| Facade names (6.3) | `facades.json` keys | |
| Go `Ptr[T]` | Go runtime template | |

Gates and tests:

- **API locks**: all six move together (`api_lock.py --update`), which classifies the change as breaking; that is expected.
  `check_sdk_signature_parity.py` keeps comparing them.
- **Conformance** (`sdks/conformance/cases.json`), one case per behaviour, in all six SDKs:
  `default_client_used_without_client`, `agent_run_sends_definition_and_prompt`, `agent_run_override_layers`,
  `agent_run_equals_client_agent_run`, `agent_stream_uses_definition`, `agent_model_string_and_config_refused_together`,
  `tool_parameter_short_form_expands`, `tool_parameter_short_form_refuses_unknown_type`, `async_tool_in_blocking_run_refused`,
  `agent_borrows_context`, `agent_skill_paths_released`, `facade_required_members_positional`,
  `facade_single_member_result_bare`. Each error code gets an assertion; the operation trace and mutation checks apply as
  for every new behaviour.
- **READMEs and docs**: each SDK README's quick start becomes the `Agent` form; `check_readme_quickstarts.py` keeps them
  compiling.

## 9. Naming summary

| Concept | Name |
|---|---|
| agent | `Agent` (value type) |
| tool | `Tool`, `AsyncTool` |
| host subagent | `Subagent`, `AsyncSubagent` |
| blackboard | `Context` |
| memory | `Memory` |
| skills | `Skills` (object), `skill_paths` (member) |
| run result | `AgentRunResponse` (unchanged) |
| per-run override | `AgentRunRequest` (unchanged name, aliases removed) |
| stream | `AgentStream` (unchanged) |
| client | `IshClient` (unchanged; optional everywhere) |
| low-level | `AgentHandlers`, `HostTool`, `ToolDescriptor`, `ToolHandler` (unchanged, documented as advanced) |

## 10. Migration and versioning

**Version: 0.2.0.** Backward compatibility is not a goal of this release. Facades are renamed, facade methods take
parameters and return bare results, `AgentRunRequest` loses its aliases and the facade options types go, with no old names
kept. Code written against 0.1.8 has to be updated; the four sibling repositories are updated in the same release. The
low-level client methods keep their shape. The full list of what changes is in
[simple-api-before-after.md](simple-api-before-after.md).

| Repository | Impact | Size today |
|---|---|---|
| `ish-examples` | Every example moves to the new surface; the six languages keep producing identical output. A few examples keep showing the request API as the advanced form. | 61 of 65 source files at `origin/main` use the request API, and most use facades |
| `ish-harness.github.io` | Quick starts, agents, tools, context, memory, skills and sandbox guides change; a new "Request API" page keeps the current material; the API reference regenerates. | 36 docs pages mention the request API |
| `ish-code` | Its agent loop can keep `client.agent_run`; its facade calls and docs examples move to the new forms. | 3 files use the agent request API |
| `ish-benchmarks` | Adapters return to roughly the 0.1.0 length: `Agent(...)`, `Tool(fn.__name__, doc, {p: "string" for p in params}, ...)`, `context=Context()`. Tool schemas stay byte-identical, so parity is unaffected. The change happens only after the 0.1.8 runs finish. | 18 files in the 0.1.8 port |

The release gate is unchanged: `verify_siblings.py` with `ish-examples`, the docs site and `ish-code` synced to 0.2.0 must
print `RESULT: PASS`.

## 11. Rejected alternatives

| Alternative | Why rejected |
|---|---|
| `Agent` as a handle object: `Agent(client, AgentOptions(...))`, created in Rust with `agent.create`, closed with `close` | Adds `AgentOptions`, a handle kind, a `close` and three generator rules, to save sending a few kilobytes of JSON per run. Its one benefit, failing at construction, is covered by `agent.validate()`. |
| Python-only shortcuts: tools from function signatures (`@tool`, type hints, docstrings), `async def` detection, keyword arguments in place of the agent value, positional `model` | Each would be a feature of one language. TypeScript and Go cannot read a function's parameter types or names at run time, and the languages that can would derive different schemas from the same function. The goal is one surface. |
| `Tool(..., async=True)` flag | `async` is a reserved word in Python, C# and Rust. With any name, the function's type is lost in C#, Java, Go and Rust, so a wrong pairing is caught at run time instead of by the compiler. |
| `Tool.blocking(...)` / `Tool.asynchronous(...)` | Works with no new row, but reads as mechanics rather than intent. Kept as the fallback if the "Tool kinds" row is not accepted ([Q3](#q3-tool-and-asynctool-or-tool-and-toolasynchronous)). |
| `model` as a string-or-`ModelConfig` union | Go and Java cannot express the union without a new row; two members (`model`, `model_config`) are identical everywhere. |
| Flattened keyword arguments on facade methods in Python (`context.set("plan", v, author="me")`) | Python-only. The trailing request object (`ContextSetRequest(author="me")`) is the same in all six. |

## 12. Open questions for the owner

### Q1. Accept the default client?

It replaces the current rule "the explicit `IshClient` is required everywhere". The default client is created and owned by
Rust, so it is identical in all six SDKs, but it is process-wide state.
**Recommendation:** yes. Keep `IshClient` for isolation, and make `ClientOptions` optional in `IshClient.open()`.

### Q2. How far should the renames go?

The table in 6.3 renames six facades. The `*Client` facades (`EvaluationClient`, `DecisionsClient`, `SecurityClient`) stay
because their nouns alone are vague.
**Recommendation:** rename the six, keep the rest, and decide any further rename case by case.

### Q3. `Tool` and `AsyncTool`, or `Tool` and `Tool.asynchronous`?

`AsyncTool` reads better and needs the "Tool kinds" row. `Tool.asynchronous(...)` needs no row.
**Recommendation:** `Tool` and `AsyncTool`. The row records a difference in how the type is declared, not in behaviour.

### Q4. Tool function signature: `(arguments, cancellation)` or `(arguments)`?

Dropping cancellation saves one ignored parameter in Python, C# and Java, but a long-running tool could then never see a
cancelled run.
**Recommendation:** `(arguments, cancellation)` in all six.

### Q5. Should single-member results be returned bare (rule 5)?

It shortens 199 methods, but adding a member to one of those responses later changes the method's return type.
**Recommendation:** yes. The API locks show such a change when it happens.

### Q6. Should `required_order` become public API (rule 4)?

Positional parameters make the order of required members part of every method's signature.
**Recommendation:** yes, after the required-member audit in section 7.

### Q7. Keep the parameter short-form detection rule?

"A top-level `"type": "object"` means JSON Schema" is ambiguous for a tool whose only parameter is named `type` with type
`object`; that tool must use full JSON Schema. The alternative, a separate `params` member beside `parameters`, is
unambiguous but adds a member to every tool.
**Recommendation:** keep the single `parameters` member; Rust documents the edge case.

### Q8. Version number

**Recommendation:** 0.2.0. Nothing needs to stay compatible, so 0.1.9 would work too; the minor bump marks that the whole
surface changed. All four sibling repositories are synced in the same release.

## 13. Implementation order (after approval)

1. Rust: default client entry point, `Agent` schema split, alias removal, `model`/`model_config`, `skill_paths`, parameter
   short form, `x-ish-handle` and `x-ish-host` annotations, required-member audit; unit tests in `ish-core`.
2. Spec: the rules in `facades.json` and `describe/runtime.json`, the renames, `Tool`/`AsyncTool`/`Subagent`/`AsyncSubagent`;
   the facade spec gate (`sdks/c/scripts/check_facades.py`) learns the new rules.
3. Emitters: all rules in all six languages in one change, with generated tests.
4. Conformance cases, API locks, READMEs, the `sdks/README.md` sections and the new "Tool kinds" row.
5. Siblings: `ish-examples`, the docs site, `ish-code`, then the `ish-benchmarks` adapters after the 0.1.8 runs.
