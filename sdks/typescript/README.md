# ISH TypeScript SDK

Node.js bindings for the ISH Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the stable C ABI of `libish_core`; the host writes tools and callbacks as ordinary JavaScript or TypeScript functions. The whole package is generated from one language-neutral description of the Rust operations (`sdks/generator/describe/api.json`); nothing in it is written by hand.

## Install

```bash
npm install ish-harness
```

- Requires Node.js 22 or newer.
- The package is ESM-only (`import`, not `require`).
- The npm package bundles `libish_core` for macOS ARM64, Linux x64, Linux ARM64 and Windows x64. On other platforms point `ISH_NATIVE_LIBRARY` (or `IshClient.open({ nativeLibrary })`) at a library you built.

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
import { IshClient, ToolHandler } from "ish-harness";

const client = IshClient.open({});
const double = {
  descriptor: {
    name: "double",
    description: "Double an integer",
    parameters: { type: "object", properties: { value: { type: "integer" } }, required: ["value"] },
  },
  handler: ToolHandler.asynchronous(async (_name: string, args) => String((args as { value: number }).value * 2)),
};
const handlers = { tools: [double], workflows: [], hostSubagents: [], hostPersistence: {} };
const request = { model: { provider: "openai_chat", name: "gpt-4o-mini" }, user_prompt: "Double 21" };

const result = await client.agentRunAsync(request, handlers, AbortSignal.timeout(30_000));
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
- Host callbacks are `ToolHandler`, `ModelHandler`, `StreamHandler`, `LifecycleHandler`, `PolicyDecisionHandler`, `PolicyCheckHandler`, `StorageHandler` and `StorageCloseHandler`, each built with `.blocking(fn)` or `.asynchronous(fn)`; every handler also receives the call's `AbortSignal`.
- An agent stream iterates synchronously (`for...of`) or asynchronously (`for await`), answers `result()` and ends with `close()`.
- Errors are one hierarchy: `IshError` (with `code` and `details`) and one class per catalogue type (`ApprovalRequiredError`, ...), carrying Rust's message verbatim.

## Building from source

```bash
cargo build -p ish-core --release
npm ci
npm run build
npm test
```

`npm test` runs the SDK suite against the library named by `ISH_NATIVE_LIBRARY`.
