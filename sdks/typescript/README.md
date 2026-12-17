# ISH TypeScript SDK

Node.js bindings for the ISH Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the stable C ABI of `libish_core`; the host writes tools and callbacks as ordinary JavaScript or TypeScript functions. The whole package is generated from one language-neutral description of the Rust operations (`sdks/generator/describe/api.json`); nothing in it is written by hand.

## Install

```bash
npm install ish-harness
```

- Requires Node.js 22 or newer.
- The package is ESM-only (`import`, not `require`).
- The npm package bundles `libish_core` for macOS ARM64, Linux x64, Linux ARM64 and Windows x64 (see Library lookup below). On other platforms point `ISH_NATIVE_LIBRARY` (or `IshClient.open({ nativeLibrary })`) at a library you built.

## Quick start

Every operation is a method of an explicit `IshClient` that takes one typed request object and answers one typed response. The bare name blocks, the `Async` suffix is asynchronous. This needs no model provider:

```typescript
import { IshClient } from "ish-harness";

const client = IshClient.open({});
const digest = client.cryptoSha256({ text: "hello" });
console.log(digest.sha256);
client.close();
```

Run an agent with a TypeScript tool. This needs a configured model provider (here OpenAI):

```typescript
import { AgentHandlers, Cancellation, IshClient, ToolHandler } from "ish-harness";

const client = IshClient.open({});
const double = {
  descriptor: {
    name: "double",
    description: "Double an integer",
    parameters: { type: "object", properties: { value: { type: "integer" } }, required: ["value"] },
  },
  handler: ToolHandler.asynchronous(async (_name: string, args) => String((args as { value: number }).value * 2)),
};
const handlers = new AgentHandlers();
handlers.tools = [double];
const request = { model: { provider: "openai_chat", name: "gpt-4o-mini" }, user_prompt: "Double 21" };

const cancellation = new Cancellation();
const result = await client.agentRunAsync(request, handlers, cancellation);
console.log(result.content);

for await (const event of await client.agentStreamAsync(request, handlers)) {
  console.log(event);
}
client.close();
```

## Shape of the API

- `IshClient.open({})` opens the client; `close()` is idempotent and every later call fails with Rust's `client_closed` error.
- Request and response objects carry the wire member names; enums are open string types with their known values as constants (`ModelProviders`-style `const` objects).
- Classes (`ContextStore`, `Sandbox`, `Plan`, ...) are created with `X.create(client, request)`, adopt a handle with `X.attach(client, handle)`, release it with `close()` and expose it as `handleId()`.
- Host callbacks are `ToolHandler`, `ModelHandler`, `StreamHandler`, `LifecycleHandler`, `PolicyDecisionHandler`, `PolicyCheckHandler`, `StorageHandler` and `StorageCloseHandler`, each built with `.blocking(fn)` or `.asynchronous(fn)`; every handler also receives the call's `Cancellation`. `AgentHandlers` starts with empty `tools`, `workflows`, `host_subagents` and `host_persistence`; set the members you serve.
- An agent stream iterates synchronously (`for...of`) or asynchronously (`for await`), answers `result()` and ends with `close()`.
- Errors are one hierarchy: `IshError` (with `code` and `details`) and one class per catalogue type (`ApprovalRequiredError`, ...), carrying Rust's message verbatim.

## Native library

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The explicit path given to the client (`nativeLibrary` in its options), trimmed; blank is none. It must name an existing regular file.
2. The `ISH_NATIVE_LIBRARY` environment variable, trimmed; blank is none. It must name an existing regular file.
3. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the package root (`native/<os>-<arch>/<file>` beside `dist/` in the npm package).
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

## Building from source

The SDK sources are generated and not committed. Run the generator once from the repository root before anything else:

```bash
python3 sdks/generator/generate.py
cargo build -p ish-core --release
npm ci
npm run build
npm test
```

`npm test` runs the SDK suite against the library named by `ISH_NATIVE_LIBRARY`.
