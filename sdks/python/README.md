# ish-harness: Python SDK for the Isolated State Harness

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/LICENSE)
[![Python](https://img.shields.io/badge/Python-3.11%2B-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/pyproject.toml)
[![Core](https://img.shields.io/badge/Core-Rust%20C%20ABI-blue.svg)](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-core)
[![Status](https://img.shields.io/badge/Status-Beta-green.svg)](https://github.com/ish-harness/ish-harness)

Idiomatic Python APIs for agents, durable workflows, context, persistence, and protocol integrations. Everything runs on the shared ISH Rust core, which the SDK calls through its C ABI with ctypes.

## Contents

- [Install](#install)
- [Quick start](#quick-start)
- [Tools and subagents](#tools-and-subagents)
- [Streaming](#streaming)
- [Errors and cancellation](#errors-and-cancellation)
- [State, policy and servers](#state-policy-and-servers)
- [Reference](#reference)
- [Documentation and links](#documentation-and-links)

## Install

```bash
pip install ish-harness
# or with uv
uv add ish-harness
```

These registry commands work once a release is published to PyPI. Until then, install from a source checkout (see [Building from source](#building-from-source)).

Requirements:

- Python 3.11 or newer.
- No third-party runtime dependencies and no compiled extension module.
- Platform wheels bundle the Rust core library (`libish_core`).

## Quick start

The whole SDK is generated from one description of the Rust core, so it has the same surface and behaviour as the other five SDKs. There is no client to open, pass or close: you build values and call them, and Rust decides everything else. A tool is a plain function and an agent is a value built from its members.

```python
from ish import Agent, Tool


def get_weather(arguments, cancellation):
    return f"Sunny in {arguments['city']}"


weather = Tool("get_weather", "Current weather for a city.", "city: string", get_weather)
agent = Agent(name="assistant", model="openai:gpt-4o", instructions="You are a helpful assistant.", tools=[weather])

result = agent.run("What's the weather in Oslo?")
print(result.content)
print(agent.run("And tomorrow?", history=result.history).content)
```

The model is a `provider:model` string and the key comes from the provider's usual environment variable (`OPENAI_API_KEY` here). An agent does not remember the conversation between runs: pass `history`, or a session id with persistence. Every call has a blocking form (the bare name) and an asynchronous form (`_async`). A blocking call runs wherever it is made: on a thread running an asyncio event loop it blocks that loop until it returns.

```python
import asyncio

from ish import Agent, AsyncTool


async def lookup_price(arguments, cancellation):
    return {"item": arguments["item"], "price": 240.0}


price = AsyncTool("lookup_price", "Look up an item's list price.", "item: string", lookup_price, read_only=True)
agent = Agent(model="openai:gpt-4o", tools=[price])


async def main():
    print((await agent.run_async("What is 15% off the lamp?")).content)


asyncio.run(main())
```

## Tools and subagents

`Tool` wraps a blocking function and `AsyncTool` an `async def`; `Subagent` and `AsyncSubagent` do the same for a function that answers a prompt. The parameters are a short string Rust parses (`"city: string, days: integer?"`); a full JSON Schema goes in a separate `schema` member. A tool function receives its arguments and a `Cancellation`, and returns any JSON-serializable value.

```python
from ish import Agent, AsyncSubagent, Subagent, Tool


def research(arguments, cancellation):
    return f"Notes on {arguments['prompt']}"


async def edit(arguments, cancellation):
    return "Looks good."


agent = Agent(
    model="openai:gpt-4o",
    tools=[Tool("get_time", "The current time.", "zone: string", lambda arguments, cancellation: "12:00")],
    subagents=[Subagent("researcher", "Researches a topic.", research), AsyncSubagent("editor", "Edits a draft.", edit)],
    web=True,
    max_turns=12,
)
print(agent.run("Research Rust FFI.").content)
```

Rust validates the names, orders the calls and dispatches them; the SDK only runs the function it was given. Objects (`Context`, `Memory`, `Sandbox`, `Plan`, `EventBus`, `Persistence`) and strings (models, skill paths, MCP server commands such as `mcp_servers=["uvx mcp-server-time"]`) are members of `Agent`.

## Streaming

`agent.stream` returns an `AgentStream`: a synchronous iterator, an asynchronous iterator, `result()` and `close()`. The run starts with the first pull and every pull is one Rust call. Closing early is not an error, and every call after `close()` fails with Rust's `stream_closed` error.

```python
from ish import Agent

agent = Agent(model="openai:gpt-4o")
stream = agent.stream("Explain event loops")
for event in stream:
    print(event.event_type)
print(stream.result().content)
```

## Errors and cancellation

Every error is generated from Rust's error-code catalogue and lives in `ish.errors`. A failed call raises `errors.IshError` or the class of its code (`errors.BudgetExceededError`, `errors.ApprovalRequiredError`, ...), with Rust's message verbatim, its stable `code`, its `raw_details` object (a class whose code documents members also has them typed, in `details`) and the host exception that caused it as `cause`.

```python
from ish import Agent, Tool, errors

delete_files = Tool("delete_files", "Delete files.", "path: string", lambda arguments, cancellation: "deleted",
                    requires_approval=True)
try:
    Agent(model="openai:gpt-4o", tools=[delete_files]).run("Delete the files in /tmp/demo.")
except errors.ApprovalRequiredError as error:
    if error.details:  # None when a member the class requires was not sent
        print("needs approval:", error.details.reason)
```

A `Cancellation` token ends a call from any thread. A cancelled agent run returns a result whose `stop_reason` is `cancelled`; other cancelled calls raise `stream_cancelled`. It is a named option of `run`, `stream` and the other long calls. Cancelling the task awaiting an `_async` call cancels the call the same way.

```python
from ish import Agent, Cancellation

token = Cancellation()
token.cancel()
result = Agent(model="openai:gpt-4o").run("never runs", cancellation=token)
print(result.stop_reason)  # cancelled
```

JSON numbers cross exactly, including integers beyond 2^53. `NaN` and `Infinity` are sent as written and Rust refuses them with `invalid_argument`.

## Sessions

`Agent.start_session()` keeps a conversation with permissions, modes, background jobs, undo and an event log. `Agent.serve_acp()` serves sessions to editors and `Agent.serve_http()` to HTTP clients. See [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md).

## State, policy and servers

Every class is built from its members; a class that owns a handle runs its Rust creator in the constructor, so an invalid configuration raises at construction (and `storage_directory()` and the other creator answers are methods). Required members are positional and optional ones are keyword arguments. Stateless classes are called statically (`Security.sanitize`, `CodeEvaluator.eval`, `Evaluation.evaluate_case`, `Decisions.decide`, `Web.fetch_page`, `Trace.parse`). Each class owns its handle and has an idempotent `close()`.

```python
from ish import Agent, Context, Memory, Persistence, Sandbox, Scratchpad, Security

context, memory = Context(), Memory()
sandbox = Sandbox(root_dir="./work")
persistence = Persistence(path="ish.db")
agent = Agent(model="openai:gpt-4o", context=context, memory=memory, sandbox=sandbox, persistence=persistence)

context.set("plan", {"steps": 3})
print(context.get("plan"))
memory.store("policy", "All changes need a review.")
sandbox.write_file("notes.txt", "hello")
print(sandbox.read_file("notes.txt"))
pad = Scratchpad()
pad.set("draft", "v1")
print(pad.get("draft"))
print(Security.sanitize("mail me at a@b.c", mask_pii=True))
```

The control plane built into `libish_core` (the default-on `server` feature of `ish-core`) runs in-process on Rust-owned threads, and so does the agent HTTP server. Port 0 binds a free port; the admin key needs at least 32 characters, and Rust generates one when none is given.

```python
from ish import ControlPlaneServer, HttpServer, Tool

# the server's handler table: one function per served route, named for it (`run` is required)
run = Tool("run", "Runs the agent for one prompt.", "prompt: string", lambda arguments, cancellation: "Sunny")
print(HttpServer([run]).start())
print(ControlPlaneServer(port=0).status())
```

## Reference

### Native library and ABI

The package is pure Python over the `libish_core` C ABI (no PyO3). Every line of it is generated by [sdks/generator/generate.py](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/generate.py): the typed API, and the kernel (`ish/_kernel.py`: the native-library loader and ctypes binding of `ish.h`, the JSON codec, the completion session and the cancellation bridge).

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The `ISH_NATIVE_LIBRARY` environment variable, trimmed of ASCII white space at both ends (space, tab, line feed, vertical tab, form feed, carriage return, and nothing else); blank is none. It must name an existing regular file by an absolute path; a relative one is `library_not_found`, so nothing is ever loaded from the current folder. The SDKs have no client or options object, so this is the only way to name a library.
2. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the `ish` package directory (`ish/native/<os>-<arch>/<file>` in a platform wheel).

The library is always loaded by the absolute path of the file found, never by a bare file name that the system loader would search for (on Windows and macOS that search includes the current folder, where a planted library could wait). On a platform with no bundled copy, set `ISH_NATIVE_LIBRARY`.

A path in step 1 that is not an existing regular file fails with `library_not_found` (detail `path`), and so does a lookup where neither step finds a file (detail `path`: the platform file name, `libish_core.so`, `libish_core.dylib` or `ish_core.dll`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

The library is loaded once, on first use, and stays loaded for the process. A library that passes no answer to the ABI check fails with `native_null`, and one whose answer is not an envelope with `envelope_malformed`; the SDK words both itself and does not ask that library again.

| OS | Architecture | Bundled copy |
| --- | --- | --- |
| linux | x86_64 | `native/linux-x86_64/libish_core.so` |
| linux | aarch64 | `native/linux-aarch64/libish_core.so` |
| macos | x86_64 | `native/macos-x86_64/libish_core.dylib` |
| macos | aarch64 | `native/macos-aarch64/libish_core.dylib` |
| windows | x86_64 | `native/windows-x86_64/ish_core.dll` |
| windows | aarch64 | `native/windows-aarch64/ish_core.dll` |

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 2.

The releases bundle `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`; the other rows are recognised, but no release carries them.

### Platform wheels

CI builds platform wheels for:

- Linux x86-64
- Linux ARM64 (AArch64)
- macOS ARM64
- Windows x86-64

Each wheel bundles the `libish_core` built for its platform and works on every supported Python version.

On any other platform `pip` installs the source distribution, which holds no library: the package installs as a pure Python wheel, and it needs a `libish_core` of the same version that you build or provide, named by `ISH_NATIVE_LIBRARY`.

### Building from source

From the `ish-harness` repository root:

1. Generate the package sources (they are not committed; this needs only Python 3, `gofmt` and `rustfmt`).
2. Build the Rust core with Cargo.
3. Point `ISH_NATIVE_LIBRARY` at the built library (`libish_core.so` on Linux, `ish_core.dll` on Windows).
4. Install the checkout with uv. The only extra is `dev` (test dependencies).
5. Smoke-test that `libish_core` loads.

```bash
python3 sdks/generator/generate.py                                    # 1
cargo build -p ish-core --release                                     # 2
export ISH_NATIVE_LIBRARY=$PWD/target/release/libish_core.dylib       # 3
cd sdks/python
uv sync --python 3.12 --all-extras                                    # 4
uv run python -c "import ish; print(ish.CodeEvaluator.eval('2 + 2'))"   # 5
```

To build a wheel that bundles the library, run `python3 build_wheel.py` from the repository root.

### Testing

With `ISH_NATIVE_LIBRARY` set and the `dev` extra installed, run the test suite from `sdks/python`:

```bash
uv run pytest
```

### Package layout

```text
sdks/python/
├── pyproject.toml         # Python package and wheel configuration
├── hatch_build.py         # Tags the wheel per platform when ish/_native/ holds libish_core
├── src/ish/               # Python API (generated by sdks/generator; ctypes kernel in _kernel.py)
├── tests/                 # Python SDK tests
├── uv.lock                # Locked development and test dependencies
├── LICENSE                # Apache 2.0
└── README.md
```

## Documentation and links

- [Quickstart](https://ish-harness.github.io/docs/getting-started/quickstart): installation, model setup, and a first agent.
- [Agent API](https://ish-harness.github.io/docs/api-reference/agent): agent options, tools, lifecycle hooks, and execution.
- [Model providers](https://ish-harness.github.io/docs/integrations/models): provider configuration and model options.
- [Persistence](https://ish-harness.github.io/docs/persistence): SQLite WAL, state snapshots, and persistence configuration.
- [Runnable examples](https://github.com/ish-harness/ish-examples/tree/main/python): current Python examples, maintained in a separate repository.
- [Benchmarks](https://github.com/ish-harness/ish-benchmarks): runners, raw traces, and result reports. Refer to each suite's current report for its methodology, sample size, metrics, and limitations.
- [Source repository](https://github.com/ish-harness/ish-harness) and [issue tracker](https://github.com/ish-harness/ish-harness/issues).

## License

Licensed under the [Apache License, Version 2.0](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/LICENSE).
