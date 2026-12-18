# Rust SDK for `ish`

The Rust SDK of the Isolated State Harness. It calls the `ish-core` runtime in process, with no C ABI layer between them: agents, tools, workflows, storage and policy all run in Rust, and the SDK carries typed requests in and typed responses out. Every SDK of the project has the same public surface: one typed request in and one typed response out per operation, a blocking form `name` and an async form `name_async`, an explicit client, and Rust's error message verbatim.

## Install

```sh
cargo add ish-harness serde_json
```

- The crate links `ish-core` directly, so no shared library has to be installed or located.
- The async forms run on a Tokio runtime; the blocking forms need none.
- JSON values (tool parameters, handler results) are `serde_json::Value`, so a program that builds one depends on `serde_json` too.

## Quick start

Call any Rust operation through its typed method. This needs no model provider:

```rust
use ish_harness::{ClientOptions, CryptoSha256Request, Error, IshClient};

fn main() -> Result<(), Error> {
    let client = IshClient::open(ClientOptions::default())?;
    let digest = client.crypto_sha256(CryptoSha256Request {
        text: Some("hello".into()),
        ..Default::default()
    })?;
    println!("{}", digest.sha256.unwrap_or_default());
    client.close()
}
```

Run an agent with a host tool and a host model. The model handler answers with Rust's model response; the tool handler receives the arguments the model chose:

```rust
use ish_harness::{
    AgentHandlers, AgentRunRequest, ClientOptions, Error, HostTool, IshClient, ModelHandler,
    ModelResponse, ToolDescriptor, ToolHandler,
};

fn main() -> Result<(), Error> {
    let client = IshClient::open(ClientOptions::default())?;
    let handlers = AgentHandlers {
        tools: vec![HostTool {
            descriptor: Some(ToolDescriptor { name: Some("echo".into()), description: Some("Echo the input.".into()), parameters: Some(serde_json::json!({"type": "object"})), ..Default::default() }),
            handler: Some(ToolHandler::blocking(|_name, _arguments, _cancel| {
                Ok(serde_json::Value::String("echoed".into()))
            })),
        }],
        model: Some(ModelHandler::blocking(|_request, _chunks, _cancel| {
            Ok(ModelResponse {
                content: Some("done".into()),
                ..Default::default()
            })
        })),
        ..Default::default()
    };
    let request = AgentRunRequest {
        user_prompt: Some("say hi".into()),
        ..Default::default()
    };
    let response = client.agent_run(request, handlers, None)?;
    println!("{}", response.content.unwrap_or_default());
    client.close()
}
```

## Calls, async forms and cancellation

- Every operation is one method on `IshClient` taking one request value and returning one response value; every method has an `_async` twin that returns a future.
- A call that takes host handlers or can be cancelled ends with the handlers and an optional `Cancellation` as the last parameter (a reference in both forms); cancelling it cancels the Rust call. Only the operations the description declares cancellable take one.
- Optional request members are `Option` values. Enums are open string-backed types (`ModelProviderKind::OPENAI_CHAT`, or `"openai_chat".into()`): Rust validates the value. Open objects carry their unknown members in an `extra` map that is empty when absent.

## Classes

Host classes (stores, workflows, policies, servers) are generated from the SDK description: `X::create(&client, request)` (and `X::create_async`) creates and owns a handle, `X::attach(&client, handle)` takes ownership of a handle you hold. `handle_id()` returns the handle and `close()` releases it (idempotent; later calls fail with Rust's `handle_closed` error).

## Streams

`client.agent_stream(request, handlers, None)` returns an `AgentStream`: it is an `Iterator` (synchronous iteration over `next`), a `futures::Stream` (asynchronous iteration over `next_async`), `result()` waits for the run and `close()` stops it early. Rust holds the demand state (`request(n)`, `agent.stream.demand`).

## Host handlers

One handler type exists per callback kind (`ToolHandler`, `ModelHandler`, `LifecycleHandler`, `PolicyDecisionHandler`, `StorageHandler`, ...). Build one with `Handler::blocking(f)` or `Handler::asynchronous(f)`; a blocking call refuses an asynchronous handler with Rust's own error.

## Errors

Every failure is an `Error`: `message()` is Rust's message verbatim, `code()` the stable code (`None` when Rust sent none), `details()` the details object (an empty map when none), `cause()` the host error that caused a failed callback (an `Option`) and `r#type()` the class name of the code. `Error::new(message, code, details, cause)` builds one (code, details and cause are optional). A `serde_json::Error` converts into `Error` (`From<serde_json::Error>`), so `?` works on JSON results: malformed or mistyped JSON is `decode_failed`, a failed write `encode_failed`, with the JSON error as the cause.

Each error class of the catalogue is a type (`ClientClosedError`, `InvalidArgumentError`, `BudgetExceededError`, ...). `BudgetExceededError::try_from(error)` returns it when the code belongs to the class, `Error::from(class)` goes back, and the classes that carry details have a `typed_details()` returning `Result<Option<_>, Error>` of their `*Details` type (`BudgetExceededDetails` carries `reason`, `total_tokens` and `total_cost_usd`; Rust decides which members a code has, and `None` means it has none).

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
