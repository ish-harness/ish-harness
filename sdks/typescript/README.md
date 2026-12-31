# ISH TypeScript SDK

Node.js bindings for the ISH Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the stable C ABI of `libish_core`; the host writes tools and callbacks as ordinary JavaScript or TypeScript functions. The whole package is generated from one language-neutral description of the Rust operations (`sdks/generator/describe/api.json`); nothing in it is written by hand.

## Install

```bash
npm install ish-harness
```

- Requires Node.js 22 or newer.
- The package is ESM-only (`import`, not `require`).
- The npm package bundles `libish_core` for macOS ARM64, Linux x64, Linux ARM64 and Windows x64 (see Library lookup below). On other platforms point `ISH_NATIVE_LIBRARY` at a library you built.

## Quick start

There is no client to open, pass or close. A tool is a plain function, and an agent is a value built from its members; Rust creates the handle on first use. The bare method name blocks, the `Async` suffix is asynchronous. This needs a configured model provider (here OpenAI, with `OPENAI_API_KEY` set):

```typescript
import { Agent, Tool } from "ish-harness";

const getWeather = (args: Record<string, unknown>) => `Sunny in ${args.city}`;
const weather = new Tool("get_weather", "Current weather for a city.", "city: string", getWeather);
const agent = new Agent({ name: "assistant", model: "openai:gpt-4o", instructions: "You are a helpful assistant.", tools: [weather] });

const result = agent.run("What's the weather in Oslo?");
console.log(result.content);
console.log(agent.run("And tomorrow?", { history: result.history }).content);
```

The model is a `provider:model` string. An agent does not remember the conversation between runs: pass `history`, or a session id with persistence. A tool that must not hold a run thread is an `AsyncTool` over an `async` function, and `runAsync` awaits the run:

```typescript
import { Agent, AsyncTool } from "ish-harness";

const lookupPrice = async (args: Record<string, unknown>) => ({ name: args.name, price: 240.0 });
const price = new AsyncTool("lookup_price", "Look up a product's list price.", "name: string", lookupPrice, { read_only: true });
const agent = new Agent({ model: "openai:gpt-4o", tools: [price] });

console.log((await agent.runAsync("What is 15% off the lamp?")).content);
```

## Shape of the API

- Every class is a value built from its members: required members are positional and optional ones are a trailing object literal (`new Sandbox({ root_dir: "./work" })`). Stateless classes are called statically (`Security.sanitize`, `CodeEvaluator.eval`, `Evaluation.evaluateCase`, `Decisions.decide`, `Web.fetchPage`, `Trace.parse`).
- Members and options carry the wire names (`max_turns`, `read_only`); methods are `camelCase`. Request and response types live in `types` and errors in `errors`; enums are open string types with their known values as constants (`ProviderKind.OPENAI_RESPONSES`).
- Tools, subagents, graph nodes and side effects are plain functions. Models, skills and MCP servers are strings on `Agent`; `Context`, `Memory`, `Sandbox`, `Plan`, `EventBus` and `Persistence` are objects passed as members.
- An object owns its handle: `close()` is idempotent, and using a closed object fails with Rust's catalogue error.
- An agent stream iterates synchronously (`for...of`) or asynchronously (`for await`), answers `result()` and ends with `close()`.
- Errors are one hierarchy in `errors`: `IshError` (with `code` and `rawDetails`) and one class per catalogue type (`ApprovalRequiredError`, ..., with typed `details` where the code documents them), carrying Rust's message verbatim.

## Streaming, errors and cancellation

A stream starts with the first pull. A `Cancellation` is a named option of `run`, `stream` and the other long calls; A cancelled agent run returns a result whose `stop_reason` is `cancelled`; other cancelled calls raise `stream_cancelled`. `Cancellation.wait` returns a `Promise`, because Node has one thread.

```typescript
import { Agent, Cancellation, Tool, errors } from "ish-harness";

const agent = new Agent({ model: "openai:gpt-4o" });
const cancellation = new Cancellation();
const stream = agent.stream("Plan a trip to Oslo.", { cancellation });
for (const event of stream) console.log(event.event_type);
console.log(stream.result().content);

const deleteFiles = new Tool("delete_files", "Delete files.", "path: string", () => "deleted", { requires_approval: true });
try {
  new Agent({ model: "openai:gpt-4o", tools: [deleteFiles] }).run("Delete the files in /tmp/demo.");
} catch (error) {
  if (error instanceof errors.ApprovalRequiredError) console.log("needs approval:", error.details?.reason);
} finally {
  cancellation.cancel();
}
```

`nextAsync` called while an earlier pull is still pending waits for that same event, so a pull raced against a timer (`Promise.race`) loses none when you pull again. An event that arrives in between is the answer of the promise you gave up on: keep that promise when other work runs before the next pull. A blocking `next` made while such a pull is pending throws `InvalidArgumentError` (`invalid_argument`), because that pull can only end once the thread is free: go on with `nextAsync`.

## Worker threads

The SDK works in `node:worker_threads`. A worker may finish, call `process.exit()` or be terminated while its calls run: what they still ask of its functions fails, and the process goes on.

## Sessions

`agent.startSession()` keeps a conversation with permissions, modes, background jobs, undo and an event log. `agent.serveAcp()` serves sessions to editors and `agent.serveHttp()` to HTTP clients. See [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md).

## State, policy and servers

```typescript
import { Agent, ControlPlaneServer, Context, HttpServer, Memory, Persistence, Sandbox, Security, Tool } from "ish-harness";

const [context, memory] = [new Context(), new Memory()];
const sandbox = new Sandbox({ root_dir: "./work" });
const persistence = new Persistence({ path: "ish.db" });
const agent = new Agent({ model: "openai:gpt-4o", context, memory, sandbox, persistence });

context.set("plan", { steps: 3 });
console.log(context.get("plan"));
memory.store("policy", "All changes need a review.");
sandbox.writeFile("notes.txt", "hello");
console.log(sandbox.readFile("notes.txt"));
console.log(Security.sanitize("mail me at a@b.c", { mask_pii: true }));

const weather = new Tool("get_weather", "Current weather for a city.", "city: string", () => "Sunny");
console.log(new HttpServer([weather]).start());
console.log(new ControlPlaneServer({ port: 8787 }).status());
```

## Native library

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The `ISH_NATIVE_LIBRARY` environment variable, trimmed of ASCII white space at both ends (space, tab, line feed, vertical tab, form feed, carriage return, and nothing else); blank is none. It must name an existing regular file by an absolute path; a relative one is `library_not_found`, so nothing is ever loaded from the current folder. The SDKs have no client or options object, so this is the only way to name a library.
2. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the package root (`native/<os>-<arch>/<file>` beside `dist/` in the npm package).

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
