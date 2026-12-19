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
needs a client: `ContextStore.create(client, ContextCreateRequest())`, though the client holds nothing in Rust.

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
    tools=[Tool("get_weather", "Get the current weather for a given city.", "city: string", get_weather)],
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

No client, no request or options objects, no handler wrappers, and the same structure in all six languages. Sections 3
to 6.6 record how the design got here; where an early section differs from a later rule, the later rule wins. Section 6.7
states the rule and its checklist, and [the tour](simple-api-tour.md) is the normative example: one program per language
that uses every public symbol.

## 3. The rules

Seven rules produce that surface. Each one is decided once, in Rust or in the language-neutral spec, and emitted identically
by every language emitter. Every language difference they rely on is already a row of the host-ergonomics table in
`sdks/README.md`, except the one named in rule 6.

| # | Rule | Replaces |
|---|---|---|
| 1 | **No client.** `IshClient` and `ClientOptions` leave the public surface. In Rust a client is only an id with an open/closed flag (`ish_ffi_client_open`, `crates/ish-core/src/ffi/c_api.rs`): it owns no handles and no state, and isolates nothing, because every handle is process-wide. Its one option, `native_library`, is already settable with `ISH_NATIVE_LIBRARY`. No constructor or method takes a client. | `IshClient.open(ClientOptions())` in every program |
| 2 | **Stateless things are values.** A thing that holds no Rust state is a generated value type with methods, built like any other generated type. `Agent` is one. It has no handle and no `close`. | `AgentRunRequest` + `client.agent_run(...)` |
| 3 | **Stateful things are objects with short names.** A thing that holds Rust state (a handle) is a facade object named by its noun: `Context`, `Memory`, `Skills`, `Sandbox`. | `ContextStore.create(client, ContextCreateRequest())` |
| 4 | **Required members are parameters.** A method's parameters are its request's required members, in Rust's `required_order` (the handle and constructor-filled members excluded), followed by the optional members as named arguments (rule 16). The SDK sends one request and Rust checks it as today (see also rules 19 and 20). Order: required members, the method's other required parameters (`tools`, functions), the other optional parameters (`cancellation`), then the named optional members. | `context.set(ContextSetRequest(key=..., value=...))` |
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
    subagents: list[Subagent] = []            # Subagent and AsyncSubagent values (the host runs them)
    subagent_definitions: list[SubagentDefinition] = []  # children Rust runs itself: instructions, model, tools, depth (wire key `subagents`)
    workflows: list[Tool] = []
    model_handler: Callable | None = None     # a host-served model (tests, local models); a plain function (rule 12)
    context: Context | None = None            # objects are members (rule 10)
    memory: Memory | None = None
    sandbox: Sandbox | None = None
    skills: Skills | None = None
    skill_paths: list[str] = []               # strings for one-setting objects (rules 7, 18)
    mcp_servers: list[str] = []
    web: bool = False
    max_turns: int | None = None
    ...                                       # every other definition member of today's AgentRunRequest

    def run(self, prompt: str, **options: Unpack[AgentRunRequest]) -> AgentRunResponse     # rules 16, 23
    def stream(self, prompt: str, **options: Unpack[AgentRunRequest]) -> AgentStream       # options include cancellation
    async def run_async(...) -> AgentRunResponse
    async def stream_async(...) -> AgentStream
    def validate(self) -> None                # optional early check (agent.options.validate)
```

`skills` (the object) and `skill_paths` (strings) are two members, not a union, because Go, Java and Rust cannot express
the union (rule 7).

### 4.2 In all six languages

**Python**

```python
agent = Agent(
    model="openai:gpt-4o",
    instructions="You are a helpful assistant.",
    tools=[Tool("get_weather", "Get the current weather for a given city.", "city: string", get_weather)],
)
print(agent.run("What's the weather in Atlanta?").content)
```

**TypeScript**

```ts
const agent = new Agent({
  model: "openai:gpt-4o",
  instructions: "You are a helpful assistant.",
  tools: [new Tool("get_weather", "Get the current weather for a given city.", "city: string", getWeather)],
});
console.log(agent.run("What's the weather in Atlanta?").content);
```

**Go**

```go
agent := ish.Agent{
    Model:        "openai:gpt-4o",
    Instructions: "You are a helpful assistant.",
    Tools:        []ish.Tool{{Name: "get_weather", Description: "Get the current weather for a given city.", Parameters: "city: string", Function: getWeather}},
}
result, err := agent.Run("What's the weather in Atlanta?")
```

**C#**

```csharp
var agent = new Agent {
    Model = "openai:gpt-4o",
    Instructions = "You are a helpful assistant.",
    Tools = [new Tool("get_weather", "Get the current weather for a given city.", "city: string", GetWeather)],
};
Console.WriteLine(agent.Run("What's the weather in Atlanta?").Content);
```

**Java**

```java
var agent = new Agent()
    .withModel("openai:gpt-4o")
    .withInstructions("You are a helpful assistant.")
    .withTools(List.of(new Tool("get_weather", "Get the current weather for a given city.", "city: string", Weather::getWeather)));
System.out.println(agent.run("What's the weather in Atlanta?").getContent());
```

**Rust** (`crates/ish-harness`)

```rust
let agent = Agent::new()
    .model("openai:gpt-4o")
    .instructions("You are a helpful assistant.")
    .tools([Tool::new("get_weather", "Get the current weather for a given city.", "city: string", get_weather)]);
println!("{}", agent.run("What's the weather in Atlanta?")?.content);
```

The structure is the same in every language. The differences are host-ergonomics rows: name spelling, member access,
construction syntax (struct literals in Go, setters in Java and Rust) and error handling.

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
context = Context()                        # the 0.1.0 blackboard, now a Rust handle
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
    is_async: bool                       # read-only: False for Tool, True for AsyncTool

class AsyncTool(Tool):                   # run returns an awaitable
    run: Callable[[Any, Cancellation], Awaitable[Any]]
```

The four required members are positional constructor parameters (rule 4). The optional ones are set the way each language
sets members of a generated type:

| Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|
| `Tool(n, d, p, f, read_only=True)` | `new Tool(n, d, p, f, { read_only: true })` | `ish.Tool{Name: n, Description: d, Parameters: p, Function: f, ReadOnly: new(true)}` | `new Tool(n, d, p, f) { ReadOnly = true }` | `new Tool(n, d, p, f).withReadOnly(true)` | `Tool::new(n, d, p, f).read_only(true)` |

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
an async tool is `ish.Tool{..., IsAsync: true}` (Go, rule 21) and `AsyncTool::new(...)` returns a `Tool` (Rust). This needs one new row:

| Area | Python | TypeScript | Go | C# | Java | Rust | Identical underneath |
|---|---|---|---|---|---|---|---|
| Tool kinds | `class AsyncTool(Tool)` | `class AsyncTool extends Tool` | `ish.Tool{..., IsAsync: true}` | `sealed class AsyncTool : Tool` | `final class AsyncTool extends Tool` | `AsyncTool::new(...)` returns `Tool` | One `Tool` value whose function is blocking or asynchronous; `tool.is_async` tells them apart in every SDK; the same wire bytes and the same refusal |

Code should read `tool.is_async` (Go `IsAsync`, the same member in all six), not test the type, because a type test has no Go or Rust equivalent. `Subagent` and
`AsyncSubagent` follow the same pattern over `HostSubagentDescriptor`.

## 6. The same rules across the whole surface

### 6.1 Before and after

The complete list, every facade method and constructor of 0.1.8 with what it becomes, is generated in
[simple-api-before-after.md](simple-api-before-after.md). The most common calls:

| Today (0.1.8) | Proposed |
|---|---|
| `client = IshClient.open(ClientOptions())` | nothing (rule 1); `ISH_NATIVE_LIBRARY` replaces `ClientOptions.native_library` |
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

(Superseded by rule 19: every object is now a value built from its members; this section records the first shape.)

Every facade with a creator operation (35 of the 52) gets one constructor shape in every SDK:

```
X(required creator members..., request?: XCreateRequest)
```

| Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|
| `Context()` | `new Context()` | `ish.NewContext()` | `new Context()` | `new Context()` | `Context::new()?` |

Facades that borrow or wrap a handle (`ProgressiveContext`, `DurableWorkflow`, `TransactionalSideEffect`, …) keep their
existing borrow and wrap constructors, without a client.

Closing is unchanged: `close()` and the language's cleanup syntax, with the finalizer row as the fallback. There is no
client to close; the native library stays loaded until the process exits, as it does today after `IshClient.close()`.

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
| `EvaluationClient`, `DecisionsClient`, `SecurityClient` | `Evaluation`, `Decisions`, `Security` | decided with rule 11 (D10) |
| `IshClient`, `ClientOptions` | removed (rule 1) | nothing in Rust needs them |

Request and response type names (`ContextSetRequest`, …) stay: they come from the operation names, and rule 4 means users
see them only for optional members.

### 6.4 The low-level layer

Superseded by rules 1, 8, 9 and 12: there is no `IshClient`, so there is no second, request-object way to call an
operation. `AgentRunRequest` stays in `types` as the per-run override of `Agent.run`. `AgentHandlers`, `HostTool`,
`ToolDescriptor`, `ToolHandler` and the handler types become internal: they are what the generated layer and the
conformance runners are built on, and every handler `Agent` needs is a plain-function member (rule 12).

`Agent.run(prompt, request, cancellation)` is by construction the same Rust call as
`client.agent_run(AgentRunRequest(...agent members..., user_prompt=prompt), AgentHandlers(tools=[...]), cancellation)`.
A conformance case checks that the two send the same bytes.

### 6.5 Second pass: what is still complex

Rules 1 to 7 fix the shape of calls. An audit of the surface they produce finds eight kinds of complexity left.
[simple-api-before-after.md](simple-api-before-after.md) lists every symbol with all fifteen rules applied. Each has a fix below,
numbered as rules 8 to 15. All of them are decided (section 12).

| # | Still complex | How much | Fix |
|---|---|---|---|
| 8 | Every operation is reachable twice: as an `IshClient` method and as a facade method | 370 of the 477 client methods duplicate a facade method | One place per operation |
| 9 | Machinery is public: claim protocols, diagnostics, normalisers and helper facades meant for the runtime itself | 10 facades (28 methods) and 25 more methods | An internal tier |
| 10 | Tools of a store are wired by hand: `agent_tools()` on each facade, then passed to the agent | 10 facades have `agent_tools` | Objects join the agent directly |
| 11 | Inconsistent names: acronyms (`A2ARouter` beside `A2aMessage`), role suffixes, `get_` prefixes, `_formatted` / `_with_engine` variants | 52 facade names, about 30 method names | Naming rules |
| 12 | Function wrappers: `ToolHandler.blocking(f)`, eight handler types, maps of handlers | every method or member that takes a function | Functions without wrappers |
| 13 | Typed-language noise: Go `ish.Ptr(...)`, Rust `Some(...into())`, C#/Java JSON constructors for tool parameters, untyped tool arguments | every agent and tool definition in Go, Rust, C#, Java | Plain values |
| 14 | `agent.Run(prompt, nil, nil)` in Go and `run(prompt, None, None)` in Rust | every method with optional parameters, in two SDKs | Short call forms |
| 15 | One flat namespace: the top-level module exports 1,375 names (506 requests, 486 responses, 52 errors) | Python, and the same in the other five | Two namespaces |

#### Rule 8: one place per operation

`IshClient` is removed (rule 1). Every operation is a method of exactly one thing: a
facade, `Agent`, or a new facade for the 107 operations that have none today (grouped by prefix: `mcp` 16, `agent` 12,
`async_fleet` 9, `approval` 8, `tool` 7, `workflow` 7, `model` 6, …). Operations that exist only for the SDKs' own
plumbing (`abi.*`, `host.*`, `handle.*`, `env.*`, `schema.*`, `stream.*`, `id.*`, `output.*`) become internal (rule 9).

With `Agent` carrying every handler as a member (rule 12), `AgentHandlers`, `HostTool`, `HostWorkflow`, `HostSubagent`,
`ToolDescriptor` and `client.agent_run` leave the public surface too. Conformance cases call the facades, which run the same
operations.

#### Rule 9: an internal tier

Rust already has an `internal` flag on operations (6 of 491 set today). An internal operation is not emitted into the
public SDK surface; the kernels and the conformance runners still reach it. The final list (decided, D8):

| Kind | Internal |
|---|---|
| Helper facades | `SubagentSupport`, `PromptAssembler`, `PromptCache`, `ToolDefinitions`, `ContextOffloader`, `ContextCompactor`, `RunnerRegisters`, `RunnerCheckpointStore`, `ModelProviders` (replaced by `model="provider:name"`), `ProgressiveContext` (replaced by `Agent.context`) |
| Claim protocols | `AsyncJobStore`: `renew`, `release_claim`, `complete_claimed`, `fail_claimed`, `cancel_claimed`, `update_claimed`, `reconcile`. `PersistenceStore`: `claim_irreversible_intent`, `save_snapshot_claimed`, `claim_resume`, `finish_resume`, `reconcile_resume`, `resolve_side_effect_status`. `DurableWorkflow.reconcile_claim` |
| Diagnostics | `PersistenceStore`: `get_ring_buffer_stats`, `set_diagnostic_capacity`, `record_commit_latency`, `get_commit_latency_percentiles`, `commit_latency_samples`. `BoundedMailbox.static_telemetry_tags`. `EventBus`: `clear_delivery_failures`, `record_callback_failure` |
| Normalisers | `EvaluationClient.normalize_concurrency`, `DataPlanePolicy.normalize_callback_result`, `Scratchpad.normalize_entries` |

Result: 42 public facades instead of 52, and about 295 public facade methods instead of 357 (312 in the generated list, which also counts `Fleet` and `HttpServer`). It also removes 16 of the 21
methods that rule 4 would give three or more positional parameters. The five left read naturally in order:
`context.patch(key, path, content)`, `persistence.save_span(span_id, trace_id, name)`,
`guardrail.check_all(handles, stage, payload)`, `graph.add_conditional(from, branches, default)` and
`http_server_policy.notify_webhook(url, snapshot_id, reason, action)`. `McpServer.register(kind, descriptor, has_handler)`
is replaced by passing `Tool` values (rule 12).

#### Rule 10: objects join the agent directly

Rust already adds the context tools and prompt when a run gets a `context_handle`. The same holds for every object that has
`agent_tools` today: the agent takes the object, and Rust adds its tools and prompt block.

```python
agent = Agent(model="openai:gpt-4o", context=Context(), memory=Memory(), sandbox=Sandbox(), skills="./skills", web=True)
```

Rust adds `memory`, `sandbox`, `plan`, `event_bus`, `mcp_clients` (a list) and `web` (a flag) to the agent definition, next to the
existing `context`, `skills`, `persistence`, `data_policy`, `secret_masker`, `object_table` and `blob_table` handles. The 10
`agent_tools` methods become internal.

#### Rule 11: naming

| Rule | Before | After |
|---|---|---|
| Acronyms are written as words, as the types already are (`A2aMessage`, `AguiEventType`) | `A2ARouter`, `ACPServer`, `AGUIEvent`, `AGUIStream`, `BM25Index`, `OTelInterceptor` | `A2aRouter`, `AcpServer`, `AguiEvent`, `AguiStream`, `Bm25Index`, `OtelExporter` (6.9) |
| A facade is its noun, without a role suffix | `DataPlanePolicy`, `DurableWorkflow`, `WorkflowGraphBuilder`, `MetricsInterceptor`, `AgentsMdMemory`, `ApprovalResumeSession`, `TransactionalSideEffect`, `EvaluationClient`, `SecurityClient`, `DecisionsClient` | `DataPolicy`, `Workflow`, `Graph`, `Metrics`, `AgentsMd`, `ApprovalSession`, `SideEffect`, `Evaluation`, `Security`, `Decisions` |
| No `get_` prefix | `get_snapshot`, `get_step`, `get_run`, `get_prompt`, `get_path`, `get_string`, … (16) | `snapshot`, `step`, `run`, `prompt`, `path`, `string`, … |
| Model-facing text ends in `_text` | `list_formatted`, `search_formatted`, `read_formatted_slice`, `recall_formatted`, `format_scoreboard`, `format_process_output`, `format_activation`, `format_report`, `get_system_prompt_block`, `get_catalog_prompt` | `list_text`, `search_text`, `read_text`, `recall_text`, `scoreboard_text`, `process_output_text`, `activation_text`, `report_text`, `prompt_text` (memory), `prompt_text` (skills) |
| No conversion prefix | `to_sse`, `to_markdown` | `sse`, `markdown` |
| No `_with_engine` variants: the engine is an optional parameter | `check` + `check_with_engine`, `sanitize` + `sanitize_with_engine`, `unmask_with_engine`, `with_engine` | `check(..., engine=None)`, `sanitize(..., engine=None)`, `unmask(..., engine=None)` |

Names stay decided in one place (`facades.json` keys and method names), so all six SDKs follow.

#### Rule 12: functions without wrappers

Today every function is wrapped: `ToolHandler.blocking(f)`, `ToolHandler.asynchronous(f)`, and the same pair on
`ModelHandler`, `StreamHandler`, `LifecycleHandler`, `PolicyCheckHandler`, `PolicyDecisionHandler`, `StorageHandler` and
`StorageCloseHandler`.

- **A parameter that takes one function takes the function itself**, typed as the language's function type (a Python
  callable, a TypeScript function, a Go `func`, a C# `Func`, a Java functional interface, a Rust `impl Fn`). A blocking
  method takes a blocking function; its `_async` form takes an async function. `policy.check(payload, engine=my_engine)`.
- **Named functions are `Tool` / `AsyncTool` values** wherever they appear, not only in `Agent`: MCP server tools, A2A
  and ACP handlers. The name is in the value, so there are no `dict[str, ToolHandler]` maps.
- **Graph nodes** are added with their function: `graph.add_node("plan", plan_step)`.
- **Agent callbacks are members** holding blocking functions: `on_event`, `on_lifecycle`, `policy`, `model_handler`. A
  callback that is often async (the host model) gets a second member, `async_model_handler`; Rust refuses both.

The eight handler types and their `blocking` / `asynchronous` constructors leave the public surface.

#### Rule 13: plain values in typed languages

- **Go and Rust**: in every type people build (`Agent`, `Tool` and every request type), a member is a plain value when its
  empty value can stand for "not set" (`omitzero` in Go, `skip_serializing_if` in Rust), and a pointer or `Option` when it cannot. One rule
  decides every member, from Rust's schema default for it: a string, list or map whose default is empty or absent is plain; a number or
  boolean whose default is zero or `false` is plain; any member whose default is not its empty value (`Sandbox.root_dir`, default `"."`;
  `Agent.name`, default `"agent"`; `Agent.instructions`; `max_turns`; `timeout`; the HTTP server `port`, default 8000) and any number or
  boolean with no declared default (so `read_only` until Rust declares `false`) stays a pointer or `Option`, because the empty value is
  then a real value that must be sendable and distinguishable from "use the default". A required member is always a plain value. This edits
  the "Construction syntax" row for those two SDKs.
- **Tool parameters as a string**: the short form becomes a string Rust parses, the same literal in all six:
  `"city: string, days: integer?"`. A full JSON Schema goes in a separate `schema` member. This removes the JSON
  constructors from C#, Java, Go and Rust, and replaces the object short form of 5.2.
- **Tool arguments are a JSON object type**: Python `dict[str, Any]`, TypeScript `Record<string, unknown>`, Go
  `map[string]any`, C# `JsonObject`, Java `ObjectNode`, Rust `serde_json::Map`. Rust already refuses non-object
  arguments, so the schema can say so (`x-ish-type: json_object`), and no SDK needs a type assertion.

#### Rule 14: short call forms in Go and Rust

Go and Rust have no default parameters, so every optional parameter is written as `nil` / `None`. Each method with optional
parameters gets two forms in those two SDKs: the short one with the required parameters only, and a `With` form with all of
them.

| | Go | Rust |
|---|---|---|
| short | `agent.Run("Weather in Oslo?")` | `agent.run("Weather in Oslo?")?` |
| full | `agent.RunWith("Weather in Oslo?", request, cancellation)` | `agent.run_with("Weather in Oslo?", request, cancel)?` |

Java already has overloads for this, and Python, TypeScript and C# have default parameters. This edits the "Optional and
default parameters" row for Go and Rust.

#### Rule 15: two namespaces

The top-level module exports only what people write: `Agent`, `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent`, `Model`,
`Trace`, the 41 public classes after rule 24 and 6.10 (`AgentStream` and `EvalRun` among them), `Cancellation`, `AgentRunResponse`, `StreamEvent`,
`ModelConfig`, `ProviderKind` and `ModelChunks` (the chunk sink the model functions receive): 54 names. Request, response and data types go to `types`, and error classes to `errors`:

| Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|
| `ish.types`, `ish.errors` | `ish-harness/types`, `ish-harness/errors` | packages `ish/types`, `ish/errors` | namespaces `Ish.Harness.Types`, `Ish.Harness.Errors` | packages `…types`, `…errors` | modules `ish::types`, `ish::errors` |

#### All of it together

```python
from ish import Agent, Context, Memory, Sandbox, Tool

def get_weather(arguments, cancellation):
    return f"It is 72°F and sunny in {arguments['city']}."

agent = Agent(
    model="openai:gpt-4o",
    instructions="You are a helpful assistant.",
    tools=[Tool("get_weather", "Get the current weather for a given city.", "city: string", get_weather)],
    context=Context(), memory=Memory(), sandbox=Sandbox(), skills="./skills",
)
print(agent.run("What's the weather in Atlanta?").content)
```

```go
agent := ish.Agent{
    Model:        "openai:gpt-4o",
    Instructions: "You are a helpful assistant.",
    Tools:        []ish.Tool{{Name: "get_weather", Description: "Get the current weather for a given city.", Parameters: "city: string", Function: getWeather}},
}
result, err := agent.Run("What's the weather in Atlanta?")
```

```csharp
var agent = new Agent {
    Model = "openai:gpt-4o",
    Instructions = "You are a helpful assistant.",
    Tools = [new Tool("get_weather", "Get the current weather for a given city.", "city: string", GetWeather)],
};
Console.WriteLine(agent.Run("What's the weather in Atlanta?").Content);
```

```rust
let agent = Agent {
    model: "openai:gpt-4o".into(),
    instructions: "You are a helpful assistant.".into(),
    tools: vec![Tool::new("get_weather", "Get the current weather for a given city.", "city: string", get_weather)],
    ..Default::default()
};
println!("{}", agent.run("What's the weather in Atlanta?")?.content);
```

TypeScript and Java follow the same pattern (`new Tool("get_weather", "…", "city: string", getWeather)`).

What would still not be simple after rules 8 to 15, and is left as it is on purpose:

- **`cancellation` in every tool function** (D3): kept so long tools can stop.
- **Multi-member results** (118 methods): they return a named type because they return several things.
- **`AgentRunResponse`**: kept as is (D14); it matches the Rust operation `agent.run`.

### 6.6 Third pass: no client, no request objects, no empty objects

Writing one script that uses every symbol (the [tour](simple-api-tour.md)) exposed three more kinds of ceremony. These
rules finish the surface; after them, no call in any language names a client, builds a request object only to set
optional members, or creates an object only to call a function.

| # | Still complex | Fix |
|---|---|---|
| 1 (revised) | `IshClient` / `ClientOptions`, even as an optional parameter | Removed (rule 1): a client holds nothing in Rust |
| 16 | `McpClient(types.McpTransportStartRequest(command="..."))`, `security.sanitize(types.SecuritySanitizeRequest(...))`: a request type named only to set optional members | Optional members are named arguments of the call |
| 17 | `Security().sanitize(...)`, `CodeEvaluator().eval_code(...)`: an empty object built only to call a function | Classes with no state have static methods |
| 18 | `mcp=[McpClient(...)]`, `run_graph(graph.build().graph, ...)`, `A2aMessage(..., message_id=..., timestamp=...)`: an object, a step or a value the caller should not have to supply | Plain values join directly; Rust fills what it can |

#### Rule 16: optional members are named arguments

A constructor or method takes its required members as positional parameters (rule 4) and its optional members as named
arguments in the language's own way. The request type stays in `types` and is what is sent; it is just not written.

| Language | Spelling | Example |
|---|---|---|
| Python | keyword arguments, typed with `**options: Unpack[XRequest]` | `Sandbox(root_dir="./work")`, `agent.run("And tomorrow?", history=result.history)` |
| TypeScript | a trailing object literal, typed `Partial<XRequest>` | `new Sandbox({ root_dir: "./work" })` |
| C# | generated optional named parameters, one per member | `new Sandbox(rootDir: "./work")` |
| Go | the `With` form takes the request as a struct literal (rule 14) | `ish.NewSandboxWith(types.SandboxCreateRequest{RootDir: new("./work")})` |
| Java | the request as the last argument, with `with` setters (Java has no named arguments) | `new Sandbox(new SandboxCreateRequest().withRootDir("./work"))` |
| Rust | the request as a struct literal | `Sandbox::with(SandboxCreateRequest { root_dir: "./work".into(), ..Default::default() })?` |

Go, Java and Rust have no named arguments, so the type name stays there; Python, TypeScript and C# never write it. This
edits the "Optional and default parameters" row; it adds no behaviour, since Rust receives the same request either way.

#### Rule 17: no state, static methods

`Security`, `CodeEvaluator`, `Evaluation`, `Decisions`, `Web` and `Trace` hold no handle. Their
methods become static, and they lose their constructor and `close`: `Security.sanitize(payload="...", mask_pii=True)`,
`ish.Security.Sanitize(...)` in Go (a package-level value of an empty struct type, so the call has the same shape),
`Security::sanitize(...)` in Rust. 27 methods become static and 5 constructors go (`HttpServerPolicy` is internal under rule 24).

`HttpServer` is the one class that is not stateless here: its tools are its named handlers (`HttpServer([serve])`), and the tool named `run` serves an agent (`run {prompt}` returns the agent's result).

#### Rule 18: plain values join directly, and Rust fills what it can

- **One-setting objects are strings on `Agent`**, as `model` and `skill_paths` already are (rule 7): `mcp_servers=["npx -y
  mcp-server-time", "https://mcp.example.com"]` (a command or a URL). `mcp_clients=[McpClient(...)]` stays for a configured client.
- **Objects are passed, not their parts**: `workflow.run_graph(graph, state)` takes the `Graph`, not `graph.build().graph`;
  Rust builds it. The same applies wherever a method takes another object's handle or build result.
- **Enums take their strings** where the language allows it (Python `Literal`, TypeScript string unions, Go untyped
  constants, C#'s existing implicit conversion): `emit("token")`. Java and Rust write the constant (`AguiEventType.TOKEN`).
- **Error details are a property**: `error.details.reason` replaces `error.typed_details().reason` in all six.
- **Rust fills generated values**: required members Rust can produce (`message_id`, `timestamp`, `idempotency_key` when
  derivable from `intent_id` and `step_id`) become optional, part of the required-member audit in section 7.

#### The result

```python
agent = Agent(
    model="openai:gpt-4o",
    instructions="You are a helpful assistant.",
    tools=[weather, page],
    subagents=[Subagent("researcher", "Researches a topic.", research)],
    context=Context(), memory=Memory(), sandbox=Sandbox(root_dir="./work"),
    skill_paths=["./skills"], mcp_servers=["npx -y mcp-server-time"], web=True,
)
print(agent.run("What's the weather in Oslo?").content)
print(Security.sanitize(payload="mail me at a@b.c", mask_pii=True))
```

### 6.7 Final pass: the simplicity rule, applied to every symbol

The owner rule, verbatim in intent: **the simplest code across all symbols, all crates and all definitions, in all six
languages.** Rules 1–18 applied it piece by piece. Rules 19–26 close the categories that were still open, and the
checklist after them is the test every symbol must pass, so the rule never has to be restated.

#### Rule 19: every object is a value until first use

Every class (`Context`, `Sandbox`, `Workflow`, `McpClient`, …) is built exactly like `Agent`: its creator request's
members are its members, and Rust creates the handle on the first method call (one generated step in every kernel:
"if no handle, call the creator with my members"). Construction cannot fail, so it needs no `must`, `?`, `throws` or
`NewXWith(types.XCreateRequest{...})`:

| Python | TypeScript | Go | C# | Java | Rust |
|---|---|---|---|---|---|
| `Sandbox(root_dir="./work")` | `new Sandbox({ root_dir: "./work" })` | `&ish.Sandbox{RootDir: new("./work")}` | `new Sandbox { RootDir = "./work" }` | `new Sandbox().withRootDir("./work")` | `Sandbox { root_dir: "./work".into(), ..Default::default() }` |

Required creator members are required members of the value (`DocumentIndex(source=...)`); Rust reports a missing one at
first use with the same `invalid_argument` it returns today. This replaces the constructor shape of 6.2 and removes the
`attach`/`borrow` constructors from the public surface (objects are passed, rule 18).

#### Rule 20: what a call needs is required

Rust's required-member audit (section 7) marks every member without which a call is meaningless as required, so it
becomes positional (rule 4) and no common call names a request type in any language: `sandbox.write_file(path,
content)`, `objects.store(text)`, `masker.register(secret)`, `masker.mask(text)`, `Security.sanitize(payload)`,
`events.publish(topic, payload)`, `mailbox.send(topic, payload)`, `permissions.check(path)`,
`data_policy.check(source_tool, target_tool)`, `fleet.launch(subagent, prompt)`, `Evaluation.evaluate_case(case, content)`.
Request types are then written only for genuinely optional settings, and only in Go, Java and Rust (rule 16).

#### Rule 21: plain scalars where zero is the default

Rule 13 decides pointers from Rust's schema default alone. Where the default of a number or boolean is itself zero or `false`
(`web`, `requires_approval`, the control-plane `port`, which asks for any free port, …), the member is a plain value with
`omitzero` / `skip_serializing_if`. A member whose default is not its empty value, or that declares no default (`max_turns`, `timeout`,
`read_only`, `parallel_safe`, `Sandbox.root_dir`), stays optional, written `new(12)` in Go and set with a setter in Rust (rule 26). If Rust's
schema later declares `default: false` for a flag, it becomes plain in all six SDKs at the next generation; no SDK decides it. In Go, which has no async functions, `AsyncTool` and
`AsyncSubagent` are `ish.Tool{..., IsAsync: true}` and `ish.Subagent{..., IsAsync: true}`: the same struct and function type,
where `Async` means the function does not hold a run thread. That is the Go cell of the "Tool kinds" row; the other five
languages keep the two named types.

#### Rule 22: crates unchanged

The Rust SDK stays the generated crate `ish-harness`, which is what every guide, example and quick start uses. The crate
layout does not change: all thirteen crates keep their names, code and publishing, and no crate is merged, moved,
renamed or deleted. The native library keeps its name (`libish_core.so`, `libish_core.dylib`, `ish_core.dll`).

The crates exist for modularity: one implementation can be replaced by another, for example a community-contributed
crate in place of `ish-models`. Exposing that modularity on the SDK surface (choosing crates from an SDK) is a possible
later direction and out of scope for 0.2.0; this release neither adds it nor makes it harder. An earlier draft of this
rule folded the implementation crates into `ish-harness`, which would have removed that modularity; it was never
requested and is withdrawn.

#### Rule 23: no placeholders

No call ever passes `None`, `nil`, `undefined`, `null` or a default value to reach a later parameter. `cancellation`,
and every optional function (`engine`, `fallback`, `status_lookup`; 6.11), becomes a host-side named option of every call that takes one (marked `x-ish-host`, never sent), next to the request's
optional members: `agent.run("And tomorrow?", history=result.history)`, `agent.stream("Plan a trip.",
cancellation=c)`; `agent.run("…", { history, cancellation })` in TypeScript; `agent.RunWith("…", types.AgentRunRequest{History: h,
Cancellation: c})` in Go; `agent.run_with("…", AgentRunRequest::new().history(h).cancellation(&c))` in Rust: the
request type gains a host-side `cancellation` member, so no new options type appears. The parameter order of
rule 4 becomes: required members, required functions or tools, then the options.

#### Rule 24: one class per concept

Two public classes may not answer the same need. The audit of the tour found five pairs:

| Before | After | Why |
|---|---|---|
| `McpClient` and `McpToolSet` (same start request; `list_tools` and `tools`) | `McpClient`, with `tools()` | one MCP connection |
| `BoundedMailbox` and `DurableMailbox` | `Mailbox`, durable when `path` is set | one mailbox, two storage modes |
| `AsyncJobStore` and `Fleet` (both list and launch jobs) | `Fleet`; the store is internal | the store is Fleet's storage |
| `Bm25Index` next to `DocumentIndex` | internal | the ranking primitive behind `DocumentIndex.search` |
| `HttpServerPolicy` next to `HttpServer` | internal | the framing rules `HttpServer` applies |

That leaves 40 public classes (41 with `EvalRun`, 6.10). `Fleet` takes `subagents` (a fleet launches subagents, not tools), and `Model` takes its
model string as its one required member, `Model("openai:gpt-4o")`, with `generate(prompt)` taking a string and `messages`
as an option (rule 20). Names drop a noun the class already says: `CodeEvaluator.eval_code` → `CodeEvaluator.eval`.

#### Rule 25: nested data is a literal

A value inside a call (a plan step, an A2A message, a decision question) is written as a literal wherever the language
types one without a name: Python `dict` (the generated types are `TypedDict`s), TypeScript object literals, C#
target-typed `new() { ... }`, Go composite literals with the element type elided. Java and Rust name the type, as they do
for every literal. `plan.update_steps([{"title": "Research", "status": "done"}])`.

#### Rule 26: the shortest construction each typed language has

- **Go** (1.26 and later, which the SDK then requires): `new(12)` replaces `ish.Ptr(12)` for the few non-zero-default
  scalars, and `errors.AsType[*errors.ApprovalRequiredError](err)` replaces the `var x; errors.As(err, &x)` pair. `ish.Ptr`
  is not generated.
- **Rust**: every value is built with generated chained setters that take `impl Into<T>`, as Java's `with` setters do:
  `Agent::new().model("openai:gpt-4o").tools([weather])`, `Sandbox::new().root_dir("./work")`. No `.into()`, `Some(...)`,
  `..Default::default()` or `.clone()` in user code (objects are cheap shared handles, taken by reference). Tool functions
  return any `Serialize` value. This edits the Rust cell of the "Construction syntax" row.

#### Rule 27: binary data is the language's byte type

Rust's schemas type binary members as a list of integers (`DataBlobStoreRequest.bytes`), or as base64 in a string
(`SandboxWasmExecuteRequest.module_b64`). Both become one schema kind, `bytes`, that is base64 on the wire and the
language's own byte type in every SDK: `bytes` (Python), `Uint8Array` (TypeScript), `[]byte` (Go), `byte[]` (C#, Java),
`Vec<u8>` (Rust). The members are named for what they hold: `data`, `module`.

#### The checklist: every symbol, every language

A symbol is in its simplest form when every answer is "no". The generator's API locks make each of these a CI check.

| Category | Question | Rule |
|---|---|---|
| Setup | Does any program open, pass or close a client, runtime or context object before its first real call? | 1 |
| Construction | Does building an object name a request or options type, take a client, or fail? | 2, 16, 19 |
| Construction | Is an object built only to call a function that needs no state? | 17 |
| Construction | Is an object built only to pass one string (a model, a path, a command)? | 7, 18 |
| Calls | Does a common call name a request type, or pass a member the callee could fill or derive? | 4, 16, 18, 20 |
| Calls | Does a call take another object's handle, id or build result instead of the object? | 10, 18 |
| Calls | Is the same operation reachable two ways? | 8 |
| Calls | Does a call pass `None`, `nil`, `undefined` or a default to reach a later parameter? | 23 |
| Classes | Do two public classes answer the same need, or is a class the plumbing of another? | 9, 24 |
| Values | Does a call name a nested data type the language could write as a literal? | 25 |
| Values | Does typed-language code need a helper or conversion (`ish.Ptr`, `.into()`, `Some`, `..Default::default()`)? | 21, 26 |
| Results | Is a one-member response wrapped? | 5 |
| Functions | Is a function wrapped (`ToolHandler.blocking(fn)`), or does it take more than `(arguments, cancellation)`? | 6, 12 |
| Values | Is a value wrapped where zero means "not set" (`ish.Ptr("x")`, `Some(x)`, `JsonNode` for a literal)? | 13, 21 |
| Names | Does a name carry a role suffix, a `get_`, an acronym in capitals, or a word the class already says? | 11 |
| Namespaces | Does the top level export a request, response or error type? | 15 |
| Crates | Does any guide, example or quick start depend on a crate other than `ish-harness`? | 22 |
| Internal | Is a plumbing operation, normaliser or diagnostic public? | 9 |
| Values | Is binary data anything but the language's byte type? | 27 |
| Names | Does one action have two verbs across classes (`has`/`contains`, `delete`/`remove`, `save_`/`log_`/`record_`), a `list_` before a noun, a keyword or builtin as a name (`from`, `input`, `export`), or a noun that reads as a verb (`Evaluation.run` for a lookup)? | 6.9 |

### 6.8 The required-member audit (rule 20)

Every public method whose request had no required member besides `handle` (93) was checked against its Rust handler. The
full table, with the file and line of each check, is [simple-api-required-audit.md](simple-api-required-audit.md).

| Result | Count | Meaning |
|---|---|---|
| REQUIRE | 59 | The handler fails without the members, or fills them with `""`/null so the call does nothing useful. They become required in the Rust schema and positional in every SDK: `Security.sanitize(payload)`, `EventBus.publish(topic)`, `Mailbox.send(topic, payload)`, `Persistence.save_step(workflow_id, step_name)`. |
| EITHER-OF | 6 | One of two forms must be given. The common form is positional and the other a named option: `ObjectTable.store(text, data=…)`, `BlobTable.store(text, data=…)` (text is what agents store; the audit table lists `bytes` first, this design chooses `text`), `Evaluation.case_id(input, id=…)`, `Evaluation.diff(before_cases, after_cases, …)`, `Evaluation.evaluate_case(case, agent_result)`, and `finish_run` as `EvalRun.finish()` or `Evaluation.finish_run(cases, captures)` (6.10). |
| NONE | 28 | Every member has a real default (limits, filters, flags, partial configuration). |

Three answers are wrong today, not only verbose: `DataPolicy.check` (both forms) with no `target_tool`, and
`Security.check_domain` with no `allowed_domains`, always answer "denied". Making the members required turns a silent
denial into an `invalid_argument` error. The audit also found that `workflow.graph.validate` accepts a `graph` member
that is an error together with the handle; `Graph.validate()` drops it, and `Workflow.validate_graph` goes (6.11):
a graph is validated one way.

### 6.9 The rename review

An independent review of every public name against the simplicity rule, checked here against the Rust handlers, found
names the earlier rules left inconsistent. Accepted:

| Was | Now | Why |
|---|---|---|
| `Evaluation.run(run_id)`, `list_runs` | `Evaluation.load_run(run_id)`, `runs` | `run` is the execute verb everywhere else; `load_run` pairs with `save_run`; no `list_` before a noun |
| `ObjectTable.string(reference)` | `ObjectTable.text(reference)` | a type name as a method; `_text` names text |
| `AguiStream.close_stream()` | `AguiStream.end()` | two `close*` on one class; it ends the event stream, `close` releases the object |
| `ApprovalSession.history(history, action_results)` | `ApprovalSession.resume_history(...)` | it builds the history to resume with; `history()` reads a log on other classes |
| `Agent.events` | `Agent.event_bus` | `events` also names stream events; the member holds an `EventBus` |
| `Agent.mcp` | `Agent.mcp_clients` | pairs with `mcp_servers` |
| `Agent.policy` | `Agent.policy_handler` | a function, named like `model_handler`; `data_policy` is the object |
| `tool.asynchronous` (Python) / `Async` (Go) | `is_async` / `IsAsync` | one member name in all six |
| `Sandbox.evaluate_expression` | removed: `CodeEvaluator.eval` | the same operation (`sandbox.eval_expression`) in two places (rule 8) |
| `Sandbox.execute`, `execute_process` | `Sandbox.execute(command, **options)` | two ways to run a command; Rust merges the per-call limits into `sandbox.execute` |
| `Persistence.workflow_steps` | removed: `Workflow.steps` | one operation in two places (rule 8) |
| `Workflow.run_step` (a Rust operation), `run_host_step` (a function) | `Workflow.run_step(step_name, step_key, function)` | users run functions; the operation form is internal |
| `DataPolicy.unmask(masker: Masker)` | `masker: SecretMasker` | the type did not exist |
| `Otel` | `OtelExporter` | a bare acronym; matches its request types |
| `WebTools` | `Web` | it holds no tools any more |
| `Mailbox.send` (two signatures after the merge) | `send(topic, payload, **options)` | one class, one signature |
| `Evaluation.claim_run`, `release_run_claim`, `save_claimed_run` | internal | claim protocols are internal everywhere else (rule 9) |
| `Context.blackboard_action`, `Context.tool_action`, `EventBus.run_tool` | internal | agent-tool dispatch; objects join the agent instead (rule 10) |
| `SecretMasker.unmask_nested_host` | internal | the host-sanitizer path of `unmask_nested`; Rust chooses it |
| `A2aRouter.create_message`, `append_message`, `route_message` | internal | `send` builds, records and routes a message |
| `CycleDetector.record` (hash), `record_event` (payload) | `CycleDetector.record(tool_name, payload=…)` | one action; Rust hashes the payload |
| `BlobTable.clear` (forgets the index, keeps files), `purge` | `BlobTable.clear()` deletes everything; the old `clear` is internal | three emptying verbs; the index-only one leaves orphan files |
| `Context.prompt` | `Context.prompt_text` | rule 11's `_text` for model-facing text |
| `McpClient.list_prompts`, `list_resources` | `prompts`, `resources` | match `tools` |
| `BlobTable.len`, `ObjectTable.len` | `count` | `len` is an abbreviation outside Python and Rust |
| `BlobTable.contains`, `ObjectTable.contains` | `has` | one verb, as `Context.has` |
| `Skills.remove` | `Skills.delete` | one verb, as every other store |
| `Persistence.list_spans`, `list_spans_by_trace`, `list_traces`, `list_workflows` | `spans`, `spans_by_trace`, `traces`, `workflows` | no `list_` before a noun |
| `Persistence.log_span`, `record_diagnostic` | `save_span`, `save_diagnostic` | one write verb on the class |
| `Persistence.wal_mode` | `journal_mode` | SQLite's own name for the setting |
| `SecretMasker.resolve_secret_reference` | `resolve_reference` | the class already says secret |
| `Scratchpad.export` | `entries` | says what it returns |
| `AgentStream.request(n)` | `demand(n)` | `request` names the request types; matches `AgentStreamDemandResponse` |
| `Permissions.explain` | `check` | it is `permissions.check`; pairs with `check_tool_call`, `check_file_tool` |
| `Graph.add_conditional(from_, …)`, `add_edge(from_, to)` | `add_branch(source, …)`, `add_edge(source, target)` | no keyword escaping; `add_branch` is a noun like `add_edge` |
| `Decisions.decide(input, …)`, `Evaluation.case_id(input, …)` | `decide(text, …)`, `case_id(text, …)` | `input` is a Python builtin (`case_id` found in round 5) |
| `Sandbox.run_wasi_module(module_b64)` | `run_wasi_module(module: bytes)` | rule 27 |
| `OtelExporter.genai()` | `genai_enabled()` | says it is a flag |

Kept, with the reason:

| Suggestion | Kept | Why |
|---|---|---|
| `Model.model` → `Model.name` | `model` | the value is a `provider:name` string, the same as `Agent.model`; `ModelConfig.name` is only the provider's model name (`gpt-5`). It is positional in five languages (`Model("openai:gpt-4o")`); only Go writes the member |
| Restore `get_` on `Persistence` lookups | `snapshot(id)`, `intent(id)` | rule 11: a noun names a lookup; `get` alone is the key-value verb (`Context.get(key)`) |
| `AguiEvent.sse` → `to_sse`, `Plan.markdown` → `to_markdown` | `sse`, `markdown` | rule 11: no `to_`; a noun names the representation |
| `Sandbox.delete` → `delete_file` | `delete` | it also deletes directories (`recursive`) |
| `Context.read_text` → `read_slice_text` | `read_text` | the slice bounds are its options |

### 6.10 Review round 2

The second round checked the generated surface, the tour and 6.9 together. Each blocking finding, checked against the
rules and the code:

| Finding | Resolution |
|---|---|
| `attach` / `borrow` still on every stateful class | Removed from the generated list, as rule 19 already says |
| `DataPolicy.check` and `sanitize` twice (plain and engine forms) | One method each with an optional `engine` |
| `Mailbox` and `McpClient` still two classes each in the list | Merged: `Mailbox(path=None, …)` with one `send`, `pop`, `stats`; `McpClient.tools()` |
| `SideEffect.execute` takes `idempotency_key` | Rust derives it from `intent_id` and `step_id` (rule 18); four positional members |
| `Fleet.launch` without `prompt` | `launch(subagent_name, prompt, …)` |
| `Graph.add_node(node: GraphNode)` | `add_node(name, function, …)` (rule 12) |
| `McpServer.register(kind, descriptor, has_handler)` public | Internal: tools are passed to `serve_stdio(tools)` |
| Required constructor members positional in Python only | Positional in Python, TypeScript, C#, Java and Rust, as `Tool` already is (rule 4); Go writes struct members. The tour is fixed for `Model`, `DocumentIndex`, `Workflow`, `ApprovalSession`, `SideEffect`, `Fleet`, `HttpServer` |
| `Model.model` vs `Model.name` | Kept `model`, with the reason in 6.9 |
| `store` positional `bytes` in the audit vs `text` in the list | `text`, stated in 6.8 |
| `Evaluation.finish_run(run: Run)` names a type that does not exist | A prepared run is an object: `Evaluation.prepare_run(cases) -> EvalRun`, with `EvalRun.record_case(agent_result)` and `EvalRun.finish()`; `Evaluation.finish_run(cases, captures)` stays for the stateless form |
| `AgentStream.result()` returns `None` before the end | Returns `AgentRunResponse` and fails with `stream_not_finished` before the end |

Suggestions accepted: `Context.sections`, `Skills.files` (no `list_`); `Permissions.check_file_tool` returns the
decision (the boolean form is internal), so every `check*` returns a decision; internal: `Persistence` resume claims and
diagnostics, `EventBus` delivery-failure records, `BlobTable` cache controls (`count()` returns `int`), `Metrics` and
`OtelExporter` `on_lifecycle`, `ControlPlaneServer` getters (`status()` has them), `Fleet.register_subagent`,
`AcpServer.handle_rpc` (one entry point, `serve_rpc`); `Guardrail.check_all(guardrails, command)` takes objects;
`AguiEvent` is a value with no `close` (rule 2).

Not a finding: the tour writes `"stable_idempotency"` in C# because the C# SDK already converts strings to its enums
(rule 18); Java and Rust write the constant.

### 6.11 Review round 3

Every round-2 item was resolved. The third round found six more inconsistencies, all fixed:

| Finding | Resolution |
|---|---|
| The TypeScript and C# tours read `stream.result()?.content` after `result()` became non-nullable | `stream.result().content` |
| TypeScript iterated `stream as Iterable<StreamEvent>` | `AgentStream` implements `Iterable<StreamEvent>` in TypeScript, as it is iterable in the other five |
| Optional functions (`engine`, `fallback`, `status_lookup`) came before `cancellation`, so reaching `cancellation` meant passing `None` | Rule 23 extended: every optional function is a named option, like `cancellation` (keyword-only in Python, in the options object in TypeScript, a request member in Go, Java and Rust) |
| `Workflow(workflow_id)` positional in the tour, optional in the list | `workflow_id` is required: a workflow without an id cannot be resumed |
| `Workflow.run_graph` took `types.WorkflowGraph`; `Workflow.validate_graph` duplicated `Graph.validate` | `run_graph(graph: Graph, initial_state, …)`; `validate_graph` removed |
| Before/after sections 1–2 still showed positional `cancellation`, `Agent.mcp`, `Agent.policy`, `Tool.asynchronous` | Updated to `*, cancellation`, `mcp_clients`, `policy_handler`, `is_async` |

Suggestions accepted: `Skills.activate_stateless`, `activation_transition`, `attach_prompt` and `bind_tool` are internal
(prompt-assembly plumbing); `CodeEvaluator.agent_tools` is removed (`Agent(sandbox=…)` covers it); the C# tour writes
`new() { … }` for list elements (rule 25); in Rust every tool function takes `Cancellation` by value, sync and async
alike (a cheap shared handle, which an async function must own). The generated list now also has the constructors that
had no 0.1.8 creator (`SideEffect`, `Fleet`, `HttpServer`) and the new classes `EvalRun`, `Model` and `Trace`.

### 6.12 Review round 4: GO

Every round-3 item was resolved, and the reviewer gave a GO with no blocking items. Its suggestions are applied:
`Sandbox.write_file(path, content)`, `EventBus.publish(topic, payload)` and `EventBus.subscribe(pattern)` take what
every call passes as required members (rule 20); `Graph.build()` is internal, because `run_graph(graph)` and
`validate()` build the graph in Rust (rule 18); the Rust tour imports `EvalCase` and prints `generate`'s response with
`{:?}` like every other response.

### 6.13 Review rounds 5 to 9: GO, twice in a row

A fresh full pass confirmed every round-4 suggestion and found one blocking item: `Evaluation.case_id` still took a
parameter named `input`, the Python builtin 6.9 had removed from `Decisions.decide`. It is `case_id(text, …)` now, and
a scan of every public parameter found no other builtin name. Both suggestions are applied: the before/after list says
`Fleet` takes `subagents`, and the Go tour elides the element type in the `Subagents` literal (rule 25).

Round 6, a further fresh full pass, confirmed all three and gave a GO with no blocking items. Its two prose
suggestions are applied: section 8 states the Go 1.26 minimum instead of a `Ptr[T]` helper, and sections 9 and 10 no
longer describe the request API as public (D7).

Round 7, a third fresh full pass, gave a GO with no blocking items. Its two wording suggestions are applied: section 10
says the client and the request API are not public, and section 11 no longer links the superseded Q3.

Rounds 8 and 9 reviewed the same unchanged version (`8600a958`) and both gave a GO with no blocking items: the GO held
twice in a row. The one suggestion, applied afterwards: the Go snippet in 6.5 writes `ish.Tool{...}`, not `ish.NewTool(...)`.

## 7. What the Rust core adds or changes

All of it is in `crates/ish-core` and its published schemas; the generator only reads it.

| Change | Detail |
|---|---|
| No client | The kernels load the library on first use (path from `ISH_NATIVE_LIBRARY` or the packaged default, as today) and stop calling `ish_ffi_client_open`/`require_open`. `client_closed` leaves the public error list; nothing else in Rust changes. |
| `Agent` schema | A Rust struct for the agent definition, flattened into `AgentRunRequest` with serde so the two member lists cannot drift. Per-run members stay only in `AgentRunRequest`: `user_prompt`, `history`, `approved_actions`, `resume_checkpoint`, `checkpoint_run_id`, `stream_handle`, `trace_id`, `trace_context`. |
| Alias removal | `agent_name` becomes `name`; `system_prompt` and `instructions` become `instructions` only. This is a wire change for `AgentRunRequest` too; no alias is kept. |
| `model` as a string | `Agent.model` is a string parsed by `model.provider.resolve` (`provider:` prefix or name plus `base_url`); `model_config` is the full `ModelConfig`; Rust refuses both. |
| `skill_paths` | Rust builds a catalog from the paths for the run and releases it at the end. |
| Parameter short form | Normalised wherever a tool descriptor enters Rust (`agent.run`, `agent.stream.open`, `tool.from_descriptors`). |
| `x-ish-handle` annotation | On `context_handle`, `skill_catalog_handle`, `persistence_handle` and every other handle-carrying member, naming its handle kind, so the generator types the member as the facade. |
| `x-ish-host` annotation | Marks host-side members that are never sent (`tools`' functions, handlers). |
| Required-member audit | Rule 4 makes `required_order` part of the public API. Members that are needed in practice but optional in the schema get fixed (for example `skills.add_search_path` `path`, `sandbox.write_file` `content`). After that, reordering required members changes the parameter order in all six SDKs, which the API locks show. |
| Single-member results | Rule 5 reads the response schema; no Rust change beyond the audit, but adding a second member to a single-member response changes that method's return type in all six SDKs, which the API locks show. |

No new operation is needed for `Agent`: it uses `agent.run`, `agent.stream.*` and `agent.options.validate`, which exist.

## 8. Generator changes

Each change is one rule in the language-neutral description (`sdks/c/abi/facades.json`, `describe/runtime.json`, the
schemas), carried by `describe/build.py` into `api.json`, implemented once in each emitter, and covered by generated tests
that every SDK runs. `glue.json` stays empty.

| Change | Where | Precedent |
|---|---|---|
| No client (rule 1) | constructors of every facade lose the client parameter; the kernels load the library themselves | the "Null client options" row goes |
| Value types with methods (rule 2): a type in `describe/runtime.json` with `run`/`stream` methods that send itself plus the prompt to an operation | `Agent` | `ModelConfig.from_name` (a method on a generated type) |
| Required members as parameters (rule 4) | every facade method and creator | the facade `constructor_fields` rule (`DurableWorkflow(workflow_id)`) and the `agent.request.layer` rule |
| Bare single-member results (rule 5) | every facade method | replaces the current facade rule "a facade method never returns a field of the response" |
| Handle-typed members (`x-ish-handle`) | `Agent.context`, `Agent.skills`, and every request member carrying a handle | `constructor_handle_fields` already maps `persistence_handle` to `persistence` |
| `Tool`, `AsyncTool`, `Subagent`, `AsyncSubagent` value types (rule 6) | `describe/runtime.json` `agent_handlers` | `ToolHandler.blocking` / `asynchronous`, `HostTool` |
| Facade names (6.3) | `facades.json` keys | |
| Go 1.26 minimum (`new(x)`, `errors.AsType`; rule 26) | `go.mod` template | `ish.Ptr` is not generated |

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
| client | none (rule 1) |
| low-level | none public: `AgentHandlers`, `HostTool`, `ToolDescriptor`, `ToolHandler` and `client.agent_run` are internal (D7, rule 8); the kernels and conformance runners use them |

## 10. Migration and versioning

**Version: 0.2.0.** Backward compatibility is not a goal of this release. Facades are renamed, facade methods take
parameters and return bare results, `AgentRunRequest` loses its aliases and the facade options types go, with no old names
kept. Native subagent definitions stay public: 0.1.8's `AgentRunRequest.subagents: list[SubagentDefinition]` and
`Agent.add_subagent(SubagentDefinition)` become the member `Agent.subagent_definitions` (and the same per-run option); `Agent.subagents` is the host-run
`Subagent` list. Code written against 0.1.8 has to be updated; the four sibling repositories are updated in the same release. The
client and the request API are not public any more (D1, D7); the kernel operations behind them keep their shape. The full list of what changes is in
[simple-api-before-after.md](simple-api-before-after.md).

| Repository | Impact | Size today |
|---|---|---|
| `ish-examples` | Every example moves to the new surface; the six languages keep producing identical output. No example keeps the request API: it is not public (D7). | 61 of 65 source files at `origin/main` use the request API, and most use facades |
| `ish-harness.github.io` | Quick starts, agents, tools, context, memory, skills and sandbox guides change; the request-API material is removed (D7); the API reference regenerates. | 36 docs pages mention the request API |
| `ish-code` | Its agent loop moves from `client.agent_run` to `Agent` (D7: the request API is not public); its facade calls and docs examples move to the new forms. | 3 files use the agent request API |
| `ish-benchmarks` | Adapters return to roughly the 0.1.0 length: `Agent(...)`, `Tool(fn.__name__, doc, {p: "string" for p in params}, ...)`, `context=Context()`. Tool schemas stay byte-identical, so parity is unaffected. The change happens only after the 0.1.8 runs finish. | 18 files in the 0.1.8 port |

The release gate is unchanged: `verify_siblings.py` with `ish-examples`, the docs site and `ish-code` synced to 0.2.0 must
print `RESULT: PASS`.

## 11. Rejected alternatives

| Alternative | Why rejected |
|---|---|
| A default client: Rust creates one process-wide client, and every constructor takes an optional `client` | Keeps a type and a parameter on every constructor for isolation the client never gave: in Rust it is an id and an open/closed flag, and handles are process-wide |
| `Agent` as a handle object: `Agent(client, AgentOptions(...))`, created in Rust with `agent.create`, closed with `close` | Adds `AgentOptions`, a handle kind, a `close` and three generator rules, to save sending a few kilobytes of JSON per run. Its one benefit, failing at construction, is covered by `agent.validate()`. |
| Python-only shortcuts: tools from function signatures (`@tool`, type hints, docstrings), `async def` detection, keyword arguments in place of the agent value, positional `model` | Each would be a feature of one language. TypeScript and Go cannot read a function's parameter types or names at run time, and the languages that can would derive different schemas from the same function. The goal is one surface. |
| `Tool(..., async=True)` flag | `async` is a reserved word in Python, C# and Rust. With any name, the function's type is lost in C#, Java, Go and Rust, so a wrong pairing is caught at run time instead of by the compiler. |
| `Tool.blocking(...)` / `Tool.asynchronous(...)` | Works with no new row, but reads as mechanics rather than intent. Rejected (D2): `Tool` and `AsyncTool` were chosen, with the "Tool kinds" row. |
| `model` as a string-or-`ModelConfig` union | Go and Java cannot express the union without a new row; two members (`model`, `model_config`) are identical everywhere. |

## 12. Decisions

Every question is decided. Nothing is deferred: the whole surface ships in one release, 0.2.0, and is meant to stay as
stable after it as 0.1.0 was.

| # | Question | Decision |
|---|---|---|
| D1 | Remove the client? | **Yes.** `IshClient` and `ClientOptions` leave all six SDKs; no constructor takes a client (rule 1). |
| D2 | `Tool` and `AsyncTool`, or `Tool.asynchronous`? | **`Tool` and `AsyncTool`**, with the "Tool kinds" row; in Go, `ish.Tool{..., IsAsync: true}`. |
| D3 | Tool function signature | **`(arguments, cancellation)`** in all six. |
| D4 | Single-member results bare (rule 5)? | **Yes**, for all 150 methods. A later member is added as a new method, not to the response. |
| D5 | `required_order` as public API (rule 4)? | **Yes**, with the required-member audit of rule 20 done in this release (section 6.8). |
| D6 | Version | **0.2.0**, with all four sibling repositories synced in the same release. |
| D7 | One place per operation (rule 8)? | **Yes.** The request API (`client.agent_run`, `AgentHandlers`, `HostTool`, …) is not public. |
| D8 | Internal operations (rule 9)? | **Final as listed**: every row marked internal in the [before/after list](simple-api-before-after.md) (122 class methods, 170 client operations) plus rule 24's `AsyncJobStore`, `HttpServerPolicy`, `BM25Index`. No later review. |
| D9 | Objects join the agent directly (rule 10)? | **Yes.** `agent_tools()` is not public. |
| D10 | Naming rules (rule 11)? | **All of rule 11**, including `Evaluation`, `Security`, `Decisions`, `Workflow`. |
| D11 | Functions without wrappers (rule 12)? | **Yes.** No handler type appears in a public signature. |
| D12 | Plain values and string tool parameters (rule 13)? | **Yes.** `"city: string, days: integer?"`; full JSON Schema in `schema`. |
| D13 | Namespaces (rule 15) and short call forms (rule 14)? | **Both.** |
| D14 | Rename `AgentRunResponse`? | **No.** It keeps its name, matching `agent.run`. |
| D15 | Optional members as named arguments (rule 16)? | **Yes.** |
| D16 | Static stateless classes (rule 17), plain values joining directly (rule 18)? | **Yes to both.** |
| D17 | Rules 19–26? | **All**, including Go 1.26 as the Go SDK's minimum version. Rule 22 leaves the crate layout as it is: no crate is merged, moved, renamed or deleted. |
| D18 | Required-member audit (6.8), review rounds (6.9–6.13), rule 27 | Applied; reviewed by an independent reviewer model until it gave a GO on the same version twice in a row (6.13). |

The earlier Q2 (how far renames go) is replaced by D10, and Q7 (detecting the object short form of tool parameters) by
D12, which removes the object short form.

## 13. Implementation path

The plan is in [simple-api-implementation.md](simple-api-implementation.md). 0.2.0 is one change with no phases: all of
Rust, the language-neutral description, the six emitters, the tests and conformance cases, the documentation and the
sibling repositories land together on one branch, pass one set of gates on one commit, and are released together.
