# Rust SDK for `ish`

The Rust SDK of the Isolated State Harness. It calls the `ish-core` runtime in process, with no C ABI layer between them: agents, tools, workflows, storage and policy all run in Rust, and the SDK carries typed requests in and typed responses out. Every SDK of the project has the same public surface: one typed request in and one typed response out per operation, a blocking form `name` and an async form `name_async`, no client to open, and Rust's error message verbatim.

## Install

```sh
cargo add ish-harness serde_json
```

- The crate links `ish-core` directly, so no shared library has to be installed or located.
- The async forms run on a Tokio runtime; the blocking forms need none.
- JSON values (tool parameters, handler results) are `serde_json::Value`, so a program that builds one depends on `serde_json` too.

## Quick start

There is no client to open, pass or close. A tool is a plain function, an agent is a value built with chained setters, and Rust creates the handle on first use, so construction cannot fail. Tool functions return any `Serialize` value. This needs a configured model provider (here OpenAI, with `OPENAI_API_KEY` set):

```rust
use ish_harness::errors::Error;
use ish_harness::{Agent, Cancellation, Tool};
use serde_json::{Map, Value};

type Args = Map<String, Value>;

fn get_weather(args: Args, _: Cancellation) -> Result<String, Error> {
    Ok(format!("Sunny in {}", args["city"]))
}

fn main() -> Result<(), Error> {
    let weather = Tool::new("get_weather", "Current weather for a city.", "city: string", get_weather);
    let agent = Agent::new()
        .name("assistant")
        .model("openai:gpt-4o")
        .instructions("You are a helpful assistant.")
        .tools([&weather]);

    let result = agent.run("What's the weather in Oslo?")?;
    println!("{}", result.content);
    Ok(())
}
```

The model is a `provider:model` string. An agent does not remember the conversation between runs: pass `history` through a per-run request, or a session id with persistence. A tool that must not hold a run thread is an `AsyncTool`, which returns a `Tool`, and `run_async` awaits the run:

```rust
use ish_harness::errors::Error;
use ish_harness::types::AgentRunRequest;
use ish_harness::{Agent, AsyncTool, Cancellation};
use serde_json::{json, Map, Value};

type Args = Map<String, Value>;

async fn lookup_price(args: Args, _: Cancellation) -> Result<Value, Error> {
    Ok(json!({"item": args["item"], "price": 240.0}))
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let price = AsyncTool::new("lookup_price", "Look up an item's list price.", "item: string", lookup_price).read_only(true);
    let agent = Agent::new().model("openai:gpt-4o").tools([&price]);

    let result = agent.run_async("What is 15% off the lamp?").await?;
    println!("{}", result.content);
    println!("{}", agent.run_with("And tomorrow?", AgentRunRequest::new().history(&result.history))?.content);
    Ok(())
}
```

## Calls, async forms and cancellation

- A value class (`Agent`, `Tool`, ...) is built from its members with chained setters that take `impl Into<T>`. A handle class is created when it is constructed and constructing it can fail: `Sandbox::new(SandboxOptions::new().root_dir("./work"))?`. Required members are positional (`DocumentIndex::new(source, DocumentIndexOptions::new())?`), the optional ones are the fluent `<Type>Options` that is always passed (a handle with no members is `Metrics::new()?`), and there is no `.into()`, `Some(...)` or `..Default::default()` in user code. Objects are cheap shared handles, taken by reference; `close()` is idempotent and a call after it fails with `handle_closed`.
- Every method has a blocking form and an `_async` twin that returns a future. A call with optional members has a `_with` form that takes the request, built with the same setters (`agent.run_with(prompt, AgentRunRequest::new().cancellation(&cancellation))`).
- Enums are open string-backed types (`ProviderKind::OPENAI_RESPONSES`): Rust validates the value. Request and response types live in `ish_harness::types` and errors in `ish_harness::errors`.
- Stateless classes are called statically (`Security::sanitize`, `CodeEvaluator::eval`, `Evaluation::evaluate_case`, `Decisions::decide`, `Web::fetch_page`, `Trace::parse`).
- Tools, subagents, graph nodes and side effects are plain functions. Models, skills and MCP servers are strings on `Agent`; `Context`, `Memory`, `Sandbox`, `Plan`, `EventBus` and `Persistence` are objects passed as members.

## Streams

`agent.stream(prompt)` returns an `AgentStream`: it is an `Iterator` (synchronous iteration over `next`), a `futures::Stream` (asynchronous iteration over `next_async`), `result()` waits for the run and `close()` stops it early. Rust holds the demand state.

```rust
use ish_harness::errors::Error;
use ish_harness::types::AgentRunRequest;
use ish_harness::{Agent, AgentStream, Cancellation};

fn main() -> Result<(), Error> {
    let agent = Agent::new().model("openai:gpt-4o");
    let cancellation = Cancellation::new();
    let stream: AgentStream = agent.stream_with("Plan a trip to Oslo.", AgentRunRequest::new().cancellation(&cancellation))?;
    while let Some(event) = stream.next()? {
        println!("{:?}", event.event_type);
    }
    println!("{}", stream.result()?.content);
    Ok(())
}
```

## Sessions

`Agent::start_session()` keeps a conversation with permissions, modes, background jobs, undo and an event log. `Agent::serve_acp()` serves sessions to editors and `Agent::serve_http()` to HTTP clients. See [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md).

## State, policy and servers

```rust
use ish_harness::errors::Error;
use ish_harness::{
    Agent, Context, ContextOptions, ControlPlaneServer, ControlPlaneServerOptions, HttpServer, HttpServerOptionsInit, Memory,
    MemoryOptions, Persistence, PersistenceOptions, Sandbox, SandboxOptions, Tool,
};
use serde_json::json;

fn main() -> Result<(), Error> {
    let persistence = Persistence::new(PersistenceOptions::new().path("ish.db"))?;
    let context = Context::new(ContextOptions::new())?;
    let memory = Memory::new(MemoryOptions::new())?;
    let sandbox = Sandbox::new(SandboxOptions::new().root_dir("./work"))?;
    let _agent = Agent::new().model("openai:gpt-4o").context(&context).memory(&memory).sandbox(&sandbox).persistence(&persistence);

    context.set("plan", json!({"steps": 3}))?;
    println!("{:?}", context.get("plan")?);
    memory.store("policy", "All changes need a review.")?;
    sandbox.write_file("notes.txt", "hello")?;
    println!("{}", sandbox.read_file("notes.txt")?);

    let weather = Tool::new("get_weather", "Current weather for a city.", "city: string",
        |_: serde_json::Map<String, serde_json::Value>, _: ish_harness::Cancellation| Ok("Sunny"));
    println!("{:?}", HttpServer::new([&weather], HttpServerOptionsInit::new())?.start()?);
    println!("{:?}", ControlPlaneServer::new(ControlPlaneServerOptions::new().port(8787))?.status()?);
    Ok(())
}
```

## Unset and empty values

An empty `String`, a zero number or `false` on a plain member (not an `Option`) is not sent and means "not set", so Rust applies its default: `.model("")` runs the configured default model. This holds in every SDK for an empty text. A value read from the environment that must be present is checked before the configuration is built: an empty one is left out, not refused. A member whose empty, zero or false value differs from leaving it unset is an `Option`; giving it sends it.

## Errors

Every failure is an `Error` variant of the catalogue (`Error::ApprovalRequired`, `Error::BudgetExceeded`, ...). `message()` is Rust's message verbatim, `code()` the stable code (`None` when Rust sent none), `raw_details()` the raw details object (an empty map when none) and `cause()` the host error that caused a failed callback (an `Option`). `Error::new(message, code, details, cause)` builds one. A `serde_json::Error` converts into `Error` (`From<serde_json::Error>`), so `?` works on JSON results: malformed or mistyped JSON is `decode_failed`, a failed write `encode_failed`, with the JSON error as the cause.

```rust
use ish_harness::errors::Error;
use ish_harness::{Agent, Cancellation, Tool};
use serde_json::{Map, Value};

fn main() {
    let delete_files = Tool::new("delete_files", "Delete files.", "path: string", |_: Map<String, Value>, _: Cancellation| Ok("deleted"))
        .requires_approval(true);
    let outcome = Agent::new().model("openai:gpt-4o").tools([&delete_files]).run("Delete the files in /tmp/demo.");
    if let Err(Error::ApprovalRequired(error)) = outcome {
        if let Some(details) = &error.details {
            println!("needs approval: {}", details.reason);
        }
    }
}
```

The error classes whose code documents members have a typed `details` member, an `Option` of their `*Details` type (`None` when a required member was not sent); Rust decides which members a code has.

## Generated code

Everything under `crates/ish-harness/src` is generated by `sdks/generator/generate.py` from the one SDK description; it is never edited by hand. It is not committed to the repository: run `python3 sdks/generator/generate.py` from the repository root before building the crate from a checkout (the published crate contains the generated sources).

## Checks

```sh
cargo test -p ish-harness
cargo clippy -p ish-harness --all-targets -- -D warnings
python3 sdks/conformance/run.py --sdk rust
```

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md): the operation inventory every SDK exposes
- [Rust quickstart](https://ish-harness.github.io/docs/getting-started/rust)
