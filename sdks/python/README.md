# ish-harness: Python SDK for the Isolated State Harness

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/LICENSE)
[![Python](https://img.shields.io/badge/Python-3.11%2B-blue.svg)](https://github.com/ish-harness/ish-harness/blob/main/sdks/python/pyproject.toml)
[![Core](https://img.shields.io/badge/Core-Rust%20C%20ABI-blue.svg)](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-core)
[![Status](https://img.shields.io/badge/Status-Beta-green.svg)](https://github.com/ish-harness/ish-harness)

Idiomatic Python APIs for agents, durable workflows, context, persistence, and protocol integrations. Everything runs on the shared ISH Rust core, which the SDK calls through its C ABI with ctypes.

## Contents

- [Install](#install)
- [Quick start](#quick-start)
- [Host tools and handlers](#host-tools-and-handlers)
- [Streaming](#streaming)
- [Errors and cancellation](#errors-and-cancellation)
- [Operations and classes](#operations-and-classes)
- [Optional control plane](#optional-control-plane)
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

The whole SDK is generated from one description of the Rust core, so it has the same surface and behaviour as the other five SDKs. The explicit `IshClient` is required everywhere: every call takes one typed request object and returns one typed response, and Rust decides everything else.

```python
import asyncio

from ish import AgentHandlers, AgentRunRequest, ClientOptions, IshClient, ModelConfig, ProviderKind


async def main():
    client = await IshClient.open_async(ClientOptions())
    request = AgentRunRequest(
        agent_name="assistant",
        model=ModelConfig(provider=ProviderKind.OPENAI_CHAT, name="gpt-4o-mini"),
        system_prompt="Answer clearly and briefly.",
        user_prompt="Explain a Rust ownership rule in one sentence.",
    )
    response = await client.agent_run_async(request, AgentHandlers())
    print(response.content)
    await client.close_async()


asyncio.run(main())
```

Every call has a blocking form (the bare name) and an asynchronous form (`_async`). A blocking call runs wherever it is made: on a thread running an asyncio event loop it blocks that loop until it returns.

```python
from ish import AgentHandlers, AgentRunRequest, ClientOptions, IshClient

client = IshClient.open(ClientOptions())
response = client.agent_run(AgentRunRequest(user_prompt="What is 15% off $240?"), AgentHandlers())
print(response.content, response.total_tokens)
client.close()
```

`IshClient.open` loads the native library once per process (see [Native library and ABI](#native-library-and-abi)). `close()` is idempotent; every later call fails with Rust's `client_closed` error.

## Host tools and handlers

A host tool pairs a `ToolDescriptor` with the `ToolHandler` that runs it. Workflows (`HostWorkflow`) and host subagents (`HostSubagent`) are registered the same way, and a model, lifecycle, policy or storage handler is one field of `AgentHandlers`. Rust validates the names, orders the handler table and dispatches the calls; the SDK only serves the names it was given.

```python
from typing import Any

from ish import AgentHandlers, AgentRunRequest, Cancellation, ClientOptions, HostTool, IshClient, ToolDescriptor, ToolHandler


def lookup_price(name: str, arguments: Any, cancellation: Cancellation) -> Any:
    return {"item": arguments.get("item"), "price": 240.0}


handlers = AgentHandlers(tools=[HostTool(
    descriptor=ToolDescriptor(name="lookup_price", description="Look up an item's list price.", parameters={"type": "object"}),
    handler=ToolHandler.blocking(lookup_price),
)])
client = IshClient.open(ClientOptions())
response = client.agent_run(AgentRunRequest(user_prompt="What is 15% off the lamp?"), handlers)
print(response.content)
client.close()
```

Every handler type has two constructors: `blocking(function)` and `asynchronous(function)`. A blocking call needs blocking handlers; a handler that answers with an awaitable ends a blocking call with code `async_handler_in_sync_call`, so use the `_async` form of the call for `async def` handlers. Handlers receive a `Cancellation` last.

## Streaming

`agent_stream` returns an `AgentStream`: a synchronous iterator, an asynchronous iterator, `result()` and `close()`. The run starts with the first pull and every pull is one Rust call; `request(n)` adds demand. Closing early is not an error, and every call after `close()` fails with Rust's `stream_closed` error.

```python
from ish import AgentHandlers, AgentRunRequest, ClientOptions, IshClient

client = IshClient.open(ClientOptions())
stream = client.agent_stream(AgentRunRequest(user_prompt="Explain event loops"), AgentHandlers())
for event in stream:
    print(event.event_type)
result = stream.result()
print(result.content if result else None)
stream.close()
client.close()
```

## Errors and cancellation

Every error is generated from Rust's error-code catalogue. A failed call raises `IshError` or the class of its code (`BudgetExceededError`, `ApprovalRequiredError`, ...), with Rust's message verbatim, its stable `code`, its `details` object and the host exception that caused it as `cause`. `typed_details()` reads the details of a code as its typed `*Details` value (`None` when a required member is missing, for the classes that have required members).

```python
from ish import ClientOptions, IshClient, IshError

client = IshClient.open(ClientOptions())
client.close()
try:
    client.abi_version()
except IshError as error:
    print(error.code, error.message)
```

A `Cancellation` token ends a call from any thread; Rust ends the call with `stream_cancelled`. Cancelling the task awaiting an `_async` call cancels the call the same way.

```python
from ish import AgentHandlers, AgentRunRequest, Cancellation, ClientOptions, IshClient, IshError

client = IshClient.open(ClientOptions())
token = Cancellation()
token.cancel()
try:
    client.agent_run(AgentRunRequest(user_prompt="never runs"), AgentHandlers(), token)
except IshError as error:
    print(type(error).__name__, error.code)
client.close()
```

JSON numbers cross exactly, including integers beyond 2^53. `NaN` and `Infinity` are sent as written and Rust refuses them with `invalid_argument`.

## Operations and classes

Every Rust operation is one typed method of `IshClient` (`client.crypto_sha256(CryptoSha256Request(text="abc"))`). Handle-owning classes (`Scratchpad`, `PersistenceStore`, `Sandbox`, `WorkflowGraph`, ...) are created from a client with `create(client, request)`, own their handle (`close()` is idempotent and releases it) and expose the operations of that handle as typed methods. The classes that keep host handlers beyond a call (`AsyncDelegationFleet`, `AgentHttpServer`) are opened with `open_async_fleet` and `open_http_server` and hold the typed open response as `opened`.

```python
from ish import ClientOptions, CryptoSha256Request, IshClient, Scratchpad, ScratchpadCreateRequest

client = IshClient.open(ClientOptions())
print(client.crypto_sha256(CryptoSha256Request(text="abc")).sha256)
scratchpad = Scratchpad.create(client, ScratchpadCreateRequest())
print(bool(scratchpad.handle_id()))
scratchpad.close()
client.close()
```

## Optional control plane

The control plane built into `libish_core` (the default-on `server` feature of `ish-core`) runs in-process on Rust-owned threads. Port 0 binds a free port; the admin key needs at least 32 characters, and Rust generates one when none is given.

```python
import ish

client = ish.IshClient.open(ish.ClientOptions())
server = ish.ControlPlaneServer.create(client, ish.ControlPlaneStartRequest(port=0, database_path="control.sqlite3"))
print(server.url, server.status(ish.ControlPlaneStatusRequest()).running)
server.close()
client.close()
```

## Reference

### Native library and ABI

The package is pure Python over the `libish_core` C ABI (no PyO3). Every line of it is generated by [sdks/generator/generate.py](https://github.com/ish-harness/ish-harness/blob/main/sdks/generator/generate.py): the typed API, and the kernel (`ish/_kernel.py`: the native-library loader and ctypes binding of `ish.h`, the JSON codec, the completion session and the cancellation bridge).

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The explicit path given to the client (`native_library` in its options), trimmed; blank is none. It must name an existing regular file.
2. The `ISH_NATIVE_LIBRARY` environment variable, trimmed; blank is none. It must name an existing regular file.
3. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the `ish` package directory (`ish/native/<os>-<arch>/<file>` in a platform wheel).
4. The platform file name (`libish_core.so`, `libish_core.dylib` or `ish_core.dll`) for the system loader.

A path in step 1 or 2 that is not an existing regular file fails with `library_not_found` (detail `path`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

A process loads one library: the first load decides, and a later explicit path naming a different file fails with `library_already_loaded` (details `loaded` and `asked`).

| OS | Architecture | Bundled copy |
| --- | --- | --- |
| linux | x86_64 | `native/linux-x86_64/libish_core.so` |
| linux | aarch64 | `native/linux-aarch64/libish_core.so` |
| macos | x86_64 | `native/macos-x86_64/libish_core.dylib` |
| macos | aarch64 | `native/macos-aarch64/libish_core.dylib` |
| windows | x86_64 | `native/windows-x86_64/ish_core.dll` |
| windows | aarch64 | `native/windows-aarch64/ish_core.dll` |

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 3.

The releases bundle `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`; the other rows are recognised, but no release carries them.

### Platform wheels

CI builds platform wheels for:

- Linux x86-64
- Linux ARM64 (AArch64)
- macOS ARM64
- Windows x86-64

Each wheel bundles the `libish_core` built for its platform and works on every supported Python version.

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
uv run python -c "import ish; c = ish.IshClient.open(ish.ClientOptions()); print(c.crypto_info(ish.CryptoInfoRequest())); c.close()"   # 5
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
