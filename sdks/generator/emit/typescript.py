"""TypeScript emitter: the whole SDK (sdks/typescript/src and its package files) from the one SDK description
(sdks/generator/describe/api.json), the form every other emitter follows (emit/rust.py is the reference).

Emits: native.ts (library lookup, ABI check and the koffi binding of ish.h), runtime.ts (codec, completion session, pump,
cancellation bridge, handle cell), errors.ts, types.ts, handlers.ts, client.ts, facades.ts, agent.ts, index.ts, package.json
and tsconfig.json. Nothing in the SDK is written by hand; the runtime text in emit/typescript/runtime.ts is the TypeScript
form of the description's runtime section. Python stdlib only.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from typescript_classes import ClassesMixin
from typescript_native import native_ts
from typescript_util import BANNER, camel, doc, lit, param, pascal, prop, snake_words

HERE = Path(__file__).resolve().parent


class Emitter(ClassesMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]

    # ---- types ----
    def tty(self, t: dict) -> str:
        k = t["k"]
        if k in ("integer", "number"):
            return "number"
        if k == "list":
            inner = self.tty(t["of"])
            return f"({inner})[]" if "|" in inner or "=>" in inner else f"{inner}[]"
        if k == "map":
            return f"{{ [key: string]: {self.tty(t['of'])} }}"
        return {"string": "string", "boolean": "boolean", "json": "unknown"}.get(k) or t["name"]

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(TypeScript type, optional) of one member: a nullable member also admits null."""
        base = self.tty(f["type"])
        if f["nullable"]:
            base = f"{base} | null"
        optional = bool(struct.get("all_optional")) or not f["required"]
        return base, optional

    def resp_ty(self, name: str | None) -> str:
        return name if name else "unknown"

    def enum_consts(self, t: dict) -> list[tuple[str, str]]:
        out, seen = [], set()
        for v in t["values"]:
            c = re.sub(r"[^0-9A-Za-z]+", "_", v["name"]).upper().strip("_") or "EMPTY"
            if c[0].isdigit():
                c = "V_" + c
            while c in seen:
                c += "_"
            seen.add(c)
            out.append((c, v["value"]))
        return out

    def types_ts(self) -> str:
        out = [BANNER, "// The request and response types of every operation. Members carry the wire names; a struct that is open admits other members.\n\n"]
        for name in sorted(self.T):
            t = self.T[name]
            if t["kind"] == "enum":
                out.append(self.enum_ts(t))
            elif t["kind"] == "struct":
                out.append(self.struct_ts(t))
            else:
                out.append(doc(t["doc"]) + f"export type {name} = {' | '.join(t['variants'])};\n\n")
        return "".join(out)

    def enum_ts(self, t: dict) -> str:
        n = t["name"]
        consts = self.enum_consts(t)
        union = " | ".join([lit(v) for _, v in consts] + ["(string & {})"])
        body = ", ".join(f"{c}: {lit(v)}" for c, v in consts)
        return doc(t["doc"]) + f"export type {n} = {union};\n{doc('The known values of ' + n + '; any other string is accepted and validated by Rust.')}export const {n} = {{ {body} }} as const;\n\n"

    def struct_ts(self, t: dict) -> str:
        lines = [doc(t["doc"]), f"export interface {t['name']} {{\n"]
        for f in t["fields"]:
            ty, optional = self.field_ty(t, f)
            lines.append(doc(f["doc"], "  ") + f"  {prop(f['key'])}{'?' if optional else ''}: {ty};\n")
        if t["open"]:
            lines.append("  /** Members this SDK version does not know, kept as given. */\n  [extra: string]: unknown;\n")
        lines.append("}\n\n")
        return "".join(lines)

    # ---- errors ----
    DETAIL_TYPES = {"string": "string", "integer": "number", "number": "number", "boolean": "boolean", "object": "{ [key: string]: unknown }", "array": "unknown[]"}
    TAKEN = {"message", "name", "code", "details", "cause", "type", "stack", "callbackId", "callbackKind", "callbackName"}

    def error_ts(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        cb = e["callback_details"]
        callback_getters = ""
        for member, kind in (("callback_id", "number"), ("callback_kind", "string"), ("callback_name", "string | null")):
            assert member in cb, member
            test = {"number": "number", "string": "string", "string | null": "string"}[kind]
            callback_getters += (f"  /** {cb[member]['description']} */\n  get {camel(member)}(): {kind} | undefined {{\n"
                                 f"    return detail(this.details, {lit(member)}, {lit(test)}{', true' if 'null' in kind else ''}) as {kind} | undefined;\n  }}\n\n")
        out = [BANNER, "// One error hierarchy generated from the catalogue (crates/ish-core/schemas/error-codes.json). The message is Rust's, verbatim.\n\n"
               "type JsonObject = { [key: string]: unknown };\n"
               "type Factory = (message: string, details: JsonObject | undefined, cause: unknown, code: string | undefined) => IshError;\n\n"
               "const isObject = (value: unknown): value is JsonObject => typeof value === \"object\" && value !== null && !Array.isArray(value);\n\n"
               "function detailsOf(details: unknown): JsonObject {\n  return isObject(details) ? details : details == null ? {} : { value: details };\n}\n\n"
               "const KINDS: { [kind: string]: (value: unknown) => boolean } = {\n"
               "  string: (value) => typeof value === \"string\",\n  number: (value) => typeof value === \"number\" || typeof value === \"bigint\",\n"
               "  boolean: (value) => typeof value === \"boolean\",\n  object: isObject,\n  array: Array.isArray,\n  any: () => true,\n};\n\n"
               "/** A details member of the given kind; absent or of another type it is undefined (null counts for `nullable`). */\n"
               "const memberOf = (details: unknown, key: string): unknown => (isObject(details) ? details[key] : undefined);\n\nfunction accepted(value: unknown, kind: string, nullable?: boolean): boolean {\n  return KINDS[kind]!(value) || (nullable === true && value === null);\n}\n\nfunction detail(details: unknown, key: string, kind: string, nullable?: boolean): unknown {\n"
               "  const value = memberOf(details, key);\n  return accepted(value, kind, nullable) ? value : undefined;\n}\n\n",
               doc("The base of every error of the SDK: Rust's message verbatim, its stable code, its details (an object, empty when Rust sent none) and, when a host callback failed, the host's own error as the cause.")
               + "export class IshError extends Error {\n  /** The stable machine code, when Rust sent one. */\n  readonly code: string | undefined;\n  /** The details object ({} when Rust sent none). */\n  readonly details: JsonObject;\n\n"
               "  constructor(message: string, code?: string, details?: JsonObject, cause?: unknown) {\n    super(message, cause === undefined ? undefined : { cause });\n"
               "    this.name = new.target.name;\n    this.code = code;\n    this.details = detailsOf(details);\n  }\n\n"
               "  /** The catalogue type of the error's code (`ApprovalRequired`), when it has one. */\n  get type(): string | undefined {\n    return undefined;\n  }\n\n"
               + callback_getters.rstrip() + "\n}\n\n"]
        factories = []
        for cls, v in classes.items():
            first = v["codes"][0]
            body = []
            fields, reads = [], []
            for member, spec in v["details"].items():
                ts0 = [x for x in (spec["type"] if isinstance(spec["type"], list) else [spec["type"]]) if x != "null"]
                one0 = self.DETAIL_TYPES[ts0[0]] if len(ts0) == 1 else "unknown"
                fields.append(f"  /** The `{member}` details member. */\n  {prop(camel(member))}?: {one0};\n")
                reads.append(f"      {prop(camel(member))}: detail(this.details, {lit(member)}, {lit(ts0[0] if len(ts0) == 1 else 'any')}) as {one0} | undefined,\n")
            if fields:
                out.append(doc(f"The details members of a {cls} error.") + f"export interface {cls}Details {{\n" + "".join(fields) + "}\n\n")
                body.append(f"  /** The typed details; an absent or mistyped member is undefined. */\n  typedDetails(): {cls}Details {{\n    return {{\n" + "".join(reads) + "    };\n  }\n\n")
            for member, spec in v["details"].items():
                ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                ts = [x for x in ts if x != "null"]
                one = self.DETAIL_TYPES[ts[0]] if len(ts) == 1 else "unknown"
                kind = ts[0] if len(ts) == 1 else "any"
                if camel(member) in self.TAKEN:
                    continue
                body.append(f"  /** The `{member}` details member. */\n  get {camel(member)}(): {one} | undefined {{\n    return detail(this.details, {lit(member)}, {lit(kind)}) as {one} | undefined;\n  }}\n\n")
            out.append(doc(v["doc"]) + f"export class {cls}Error extends IshError {{\n"
                       f"  constructor(message: string, details?: JsonObject, cause?: unknown, code: string = {lit(first)}) {{\n    super(message, code, details, cause);\n  }}\n\n"
                       f"  get type(): string {{\n    return {lit(cls)};\n  }}\n{chr(10) + ''.join(body).rstrip() + chr(10) if body else ''}}}\n\n")
            for code in v["codes"]:
                factories.append(f"  {prop(code)}: (message, details, cause, code) => new {cls}Error(message, details, cause, code),\n")
        out.append("const FACTORIES: { [code: string]: Factory } = {\n" + "".join(factories) + "};\n\n"
                   "const plain: Factory = (message, details, cause, code) => new IshError(message, code, details, cause);\n"
                   "const textOf = (value: unknown): string | undefined => (typeof value === \"string\" ? value : undefined);\n\n"
                   "/** The typed error of a response envelope Rust returned (or the error of a call that never reached it): the class of its code, Rust's message verbatim. */\n"
                   "export function fromEnvelope(envelope: { error?: unknown; code?: unknown; details?: unknown }, cause?: unknown): IshError {\n"
                   "  const code = textOf(envelope.code);\n  const message = textOf(envelope.error) ?? \"native call failed\";\n"
                   "  return (FACTORIES[code ?? \"\"] ?? plain)(message, envelope.details as JsonObject | undefined, cause, code);\n}\n")
        return "".join(out)

    # ---- handlers ----
    def hty(self, t: dict | None) -> str:
        if t is None:
            return "void"
        return "ModelChunks" if t["k"] == "chunk_sink" else self.tty(t)

    def handlers_ts(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "// One handler type per host-callback kind: built from a blocking function (which must finish on the calling thread) or from\n"
               "// an async function (which only the async forms of the calls can wait for). Every handler also receives the cancellation signal\n"
               "// of its request: Rust abandons a request with the __ish_cancel notice.\n"
               'import { Pending, ModelChunks, type Route, type Routable } from "./runtime.js";\n'
               'import type { HostModelRequest, ModelResponse, StorageRequest, LifecycleRequest, ToolDescriptor, HostSubagentDescriptor } from "./types.js";\n\n']
        for kind, h in kinds.items():
            n = pascal(kind) + "Handler"
            params = [(param(p["name"]), self.hty(p["type"])) for p in h["params"]]
            ret = self.hty(h["returns"])
            sig = ", ".join([f"{p}: {t}" for p, t in params] + ["signal: AbortSignal"])
            args = ", ".join([p for p, _ in params] + ["signal"])
            if kind == "tool":
                route = "(ctx) => this.work(ctx.name, ctx.args, ctx.signal)"
            elif kind == "model":
                route = "(ctx) => this.work(ctx.args as HostModelRequest, new ModelChunks(ctx.core, ctx.id), ctx.signal)"
            elif kind == "storage_close":
                route = "(ctx) => this.work(ctx.signal)"
            else:
                route = f"(ctx) => this.work(ctx.args as {params[0][1]}, ctx.signal)"
            out.append(doc(h["doc"]) + f"export class {n} implements Routable {{\n"
                       f"  private constructor(\n    private readonly run: ({sig}) => {ret} | Promise<{ret}>,\n    private readonly deferred: boolean,\n  ) {{}}\n\n"
                       f"  /** A handler that runs to completion on the calling thread. */\n  static blocking(run: ({sig}) => {ret}): {n} {{\n    return new {n}(run, false);\n  }}\n\n"
                       f"  /** An asynchronous handler: only the async forms of the calls can wait for it; a blocking call refuses it. */\n  static asynchronous(run: ({sig}) => Promise<{ret}>): {n} {{\n    return new {n}(run, true);\n  }}\n\n"
                       f"  private work({sig}): unknown {{\n    return this.deferred ? new Pending(async () => this.run({args})) : this.run({args});\n  }}\n\n"
                       f"  /** @internal */\n  route(): Route {{\n    return {route};\n  }}\n}}\n\n")
        out.append(self.agent_handlers_ts())
        return "".join(out)

    def agent_handlers_ts(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        fields = []
        out = [doc(f"A {f['list']}: its descriptor and the handler that serves it.") + f"export interface {f['list']} {{\n  descriptor: {f['descriptor']};\n  handler: ToolHandler;\n}}\n\n"
               for f in ah["fields"] if f.get("list")]
        for f in ah["fields"]:
            kn = pascal(f["kind"]) + "Handler"
            ty = f"{f['list']}[]" if f.get("list") else f"{{ [name: string]: {kn} }}" if f.get("map") else kn
            init = " = []" if f.get("list") else " = {}" if f.get("map") else ""
            fields.append(doc(f["doc"], "  ") + f"  {camel(f['name'])}{'' if init else '?'}: {ty}{init};\n")
        out.append(doc(ah["description"]) + "export class AgentHandlers {\n" + "".join(fields)
                   + "\n  /** The handlers given; the lists and the persistence table are empty when absent. */\n  constructor(init: Partial<AgentHandlers> = {}) {\n    Object.assign(this, init);\n  }\n}\n\n")
        return "".join(out)

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "") -> str:
        rq, rs = req or "unknown", self.resp_ty(resp)
        default = ""
        n = camel(name)
        if self.has_key(req, "cancellation_token"):
            # the request carries a native cancellation token: the call takes the language's cancellation primitive and fills it
            return (doc(docs, "  ") + f"  {n}(request: {rq}{default}, signal?: AbortSignal): {rs} {{\n    return this.cancellable(request, signal, (filled) => this.call({lit(op)}, filled)) as {rs};\n  }}\n\n"
                    + f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {rq}{default}, signal?: AbortSignal): Promise<{rs}> {{\n"
                    f"    return (await this.cancellableAsync(request, signal, (filled) => this.callAsync({lit(op)}, filled))) as {rs};\n  }}\n\n")
        return (doc(docs, "  ") + f"  {n}(request: {rq}{default}): {rs} {{\n    return this.call({lit(op)}, request) as {rs};\n  }}\n\n"
                + f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {rq}{default}): Promise<{rs}> {{\n    return (await this.callAsync({lit(op)}, request)) as {rs};\n  }}\n\n")

    def client_ts(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"]) for m in self.d["client_methods"])
        opts = self.d["runtime"]["client"]["options"]
        assert [o["name"] for o in opts] == ["native_library"], opts
        text = BANNER + f'''import {{ Core, NativeToken, encode, makeCall, handlersCall, namesOf, tableRoute, fireAndForget, onlyNames, Session, HandleCell, type Handlers, type Routable, type JsonObject }} from "./runtime.js";
import {{ AgentStream, AsyncDelegationFleet, AgentHttpServer, composeAgent, composeInput, streamOf }} from "./agent.js";
import {{ PersistenceStore }} from "./facades.js";
import type {{ AgentHandlers, StorageHandler, StorageCloseHandler, ToolHandler }} from "./handlers.js";
//@@TYPES@@

/** Options of `Client.open`. */
export interface ClientOptions {{
  /** Path of the native ISH library to load; absent: ISH_NATIVE_LIBRARY, the library bundled with the package, the system loader. */
  nativeLibrary?: string;
}}

/** The explicit client every class and call belongs to. */
export class Client {{
  /** @internal */
  readonly core: Core;

  private constructor(core: Core) {{
    this.core = core;
  }}

  /** Opens a client (loads the native library). */
  static open(options: ClientOptions = {{}}): Client {{
    return new Client(new Core(options.nativeLibrary));
  }}

  /** The asynchronous counterpart of `open`. */
  static async openAsync(options: ClientOptions = {{}}): Promise<Client> {{
    return Client.open(options);
  }}

  /** Closes the client; every later call fails with Rust's `client_closed` error. Idempotent. */
  close(): void {{
    this.core.closed = true;
  }}

  /** The asynchronous counterpart of `close`. */
  async closeAsync(): Promise<void> {{
    this.close();
  }}

  /** Whether `close` was called. */
  isClosed(): boolean {{
    return this.core.closed;
  }}

  /** The ABI version of the native core. */
  abiVersion(): AbiVersion {{
    this.requireOpen();
    const encoded = this.core.native.ish_ffi_abi_version() as number;
    return {{ major: encoded >>> 16, minor: encoded & 0xffff }};
  }}

  /** The asynchronous counterpart of `abiVersion`. */
  async abiVersionAsync(): Promise<AbiVersion> {{
    return this.abiVersion();
  }}

  /** @internal */
  requireOpen(): void {{
    this.core.closed && this.core.requireClosed();
  }}

  /** @internal */
  call(operation: string, request: unknown): unknown {{
    this.requireOpen();
    return this.core.call(operation, request);
  }}

  /** @internal */
  async callAsync(operation: string, request: unknown): Promise<unknown> {{
    this.requireOpen();
    return this.core.callAsync(operation, request);
  }}

  /** @internal Runs a call whose request carries a native cancellation token that follows `signal`. */
  cancellable(request: object, signal: AbortSignal | undefined, run: (filled: object) => unknown): unknown {{
    this.requireOpen();
    const token = new NativeToken(this.core.native, signal);
    try {{
      return run({{ ...request, cancellation_token: token.id }});
    }} finally {{
      token.release();
    }}
  }}

  /** @internal The asynchronous counterpart of `cancellable`. */
  async cancellableAsync(request: object, signal: AbortSignal | undefined, run: (filled: object) => Promise<unknown>): Promise<unknown> {{
    this.requireOpen();
    const token = new NativeToken(this.core.native, signal);
    try {{
      return await run({{ ...request, cancellation_token: token.id }});
    }} finally {{
      token.release();
    }}
  }}

  /** @internal Runs an operation that serves the named handlers; blocking. */
  withHandlers(operation: string, request: object, handlers: Handlers, signal: AbortSignal | undefined): unknown {{
    this.requireOpen();
    return this.core.runBlocking(handlersCall(this.core, operation, request, handlers), signal);
  }}

  /** @internal The asynchronous counterpart of `withHandlers`. */
  async withHandlersAsync(operation: string, request: object, handlers: Handlers, signal: AbortSignal | undefined): Promise<unknown> {{
    this.requireOpen();
    return this.core.runAsync(handlersCall(this.core, operation, request, handlers), signal);
  }}

  /** @internal Runs a completion entry point with the handlers given (a handler per callback name and an optional fallback); blocking. */
  entry(entry: string, payload: object, handlers: Handlers, fallback: Routable | undefined, signal: AbortSignal | undefined): unknown {{
    this.requireOpen();
    return this.core.runBlocking({{ ...makeCall(this.core, entry, payload, handlers, fallback, 0), routed: this.core.retainedFor(payload) }}, signal);
  }}

  /** @internal The asynchronous counterpart of `entry`. */
  async entryAsync(entry: string, payload: object, handlers: Handlers, fallback: Routable | undefined, signal: AbortSignal | undefined): Promise<unknown> {{
    this.requireOpen();
    return this.core.runAsync(makeCall(this.core, entry, payload, handlers, fallback, 0), signal);
  }}

  /** @internal Opens a retained session (a storage connector, a fleet, an HTTP server): its handlers outlive the call until Rust's closed notice. */
  retain(open: string, payload: object, session: Session): {{ handle: string; [key: string]: unknown }} {{
    this.requireOpen();
    const data = this.core.openRetained(open, encode(payload), session) as {{ handle: string; [key: string]: unknown }};
    this.core.retained.set(data.handle, session);
    session.onClosed = () => this.core.retained.delete(data.handle);
    return data;
  }}

{methods.rstrip()}
{self.client_agent_ts()}}}
'''
        return text.replace("//@@TYPES@@\n", self.type_imports(text))

    # ---- index ----
    def index_ts(self) -> str:
        return BANNER + ('// The ISH Harness TypeScript SDK: the typed public API over the Rust core, generated from the one SDK description\n'
                         '// (sdks/generator/describe/api.json).\n'
                         'export * from "./errors.js";\nexport * from "./types.js";\nexport * from "./handlers.js";\nexport * from "./client.js";\n'
                         'export * from "./facades.js";\nexport * from "./agent.js";\nexport { ModelChunks } from "./runtime.js";\n')

    # ---- package files ----
    def package_json(self) -> str:
        v = self.d["package_version"]
        pkg = {
            "name": "ish-harness", "version": v,
            "description": "TypeScript and Node.js bindings for the ISH Rust runtime over its C ABI", "license": "Apache-2.0",
            "homepage": "https://ish-harness.github.io/",
            "repository": {"type": "git", "url": "git+https://github.com/ish-harness/ish-harness.git", "directory": "sdks/typescript"},
            "bugs": {"url": "https://github.com/ish-harness/ish-harness/issues"},
            "keywords": ["ai", "agents", "harness", "workflows", "llm", "tools", "rust"],
            "type": "module", "main": "./dist/index.js", "types": "./dist/index.d.ts",
            "exports": {".": {"types": "./dist/index.d.ts", "import": "./dist/index.js"}},
            "files": ["dist", "native/darwin-arm64/libish_core.dylib", "native/linux-x64/libish_core.so", "native/linux-arm64/libish_core.so",
                      "native/win32-x64/ish_core.dll", "README.md", "LICENSE"],
            "scripts": {"build": "tsc -p tsconfig.json", "build:native": "node scripts/build-native.mjs", "check:package": "node scripts/verify-package.mjs",
                        "prepack": "npm run check:package", "typecheck": "tsc -p tsconfig.json --noEmit",
                        "test": "npm run build && node --test --test-concurrency=1 test/*.test.mjs"},
            "engines": {"node": ">=22"}, "dependencies": {"koffi": "^3.3.8"},
            "devDependencies": {"@types/node": "^22.20.5", "typescript": "^5.9.3"},
        }
        return json.dumps(pkg, indent=2) + "\n"

    def tsconfig_json(self) -> str:
        cfg = {"compilerOptions": {"target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "rootDir": "src", "outDir": "dist",
                                   "declaration": True, "stripInternal": True, "strict": True, "skipLibCheck": True}, "include": ["src/**/*.ts"]}
        return json.dumps(cfg, indent=2) + "\n"


def render_files(description: dict, header_text: str) -> dict[str, str]:
    e = Emitter(description)
    runtime = (HERE / "typescript" / "runtime.ts").read_text(encoding="utf-8")
    close_op = description["handle_kinds"]["persistence"]["close"]
    runtime = (runtime.replace("@@CLOSE_OP@@", close_op).replace("@@REQUIRE_OP@@", "host.state.require")
               .replace("@@NULL_ANSWER@@", description["runtime"]["envelope"]["null_answer"]))
    return {
        "src/native.ts": native_ts(description, header_text),
        "src/runtime.ts": BANNER + runtime,
        "src/errors.ts": e.error_ts(),
        "src/types.ts": e.types_ts(),
        "src/handlers.ts": e.handlers_ts(),
        "src/client.ts": e.client_ts(),
        "src/facades.ts": e.facades_ts(),
        "src/agent.ts": e.agent_ts(),
        "src/index.ts": e.index_ts(),
        "package.json": e.package_json(),
        "tsconfig.json": e.tsconfig_json(),
    }
