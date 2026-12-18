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
import sys
from pathlib import Path

from typescript_classes import ClassesMixin
from typescript_native import native_ts
from typescript_util import BANNER, camel, doc, lit, param, pascal, prop, snake_words
from client_name import resolve

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library as lib  # noqa: E402

HERE = Path(__file__).resolve().parent


class Emitter(ClassesMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]

    # ---- types ----
    def tty(self, t: dict) -> str:
        k = t["k"]
        if k == "integer":
            return "number | bigint"
        if k == "number":
            return "number"
        if k == "list":
            inner = self.tty(t["of"])
            return f"({inner})[]" if "|" in inner or "=>" in inner else f"{inner}[]"
        if k == "map":
            return f"{{ [key: string]: {self.tty(t['of'])} }}"
        return {"string": "string", "boolean": "boolean", "json": "unknown"}.get(k) or t["name"]

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(TypeScript type, optional) of one member: null and unset are the same thing, so the type never admits null."""
        base = self.tty(f["type"])
        # every member is optional to set: an unset member is absent and Rust refuses a missing required one (invalid_argument)
        return base, True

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
            lines.append("  /** Members this SDK version does not know, kept as given. */\n  extra?: Record<string, unknown>;\n")
        lines.append("}\n\n")
        if t.get("string_shorthand"):
            key = t["string_shorthand"]
            lines.append(f"export namespace {t['name']} {{\n  /** The value naming only its `{key}` (the schema's string shorthand): Rust resolves the rest. */\n"
                         f"  export function {camel('from_' + key)}(value: string): {t['name']} {{\n    return {{ {prop(key)}: value }};\n  }}\n}}\n\n")
        return "".join(lines)

    # ---- errors ----
    DETAIL_TYPES = {"string": "string", "integer": "number | bigint", "number": "number", "boolean": "boolean", "object": "{ [key: string]: unknown }", "array": "unknown[]"}
    TAKEN = {"message", "name", "code", "details", "cause", "type", "stack", "callbackId", "callbackKind", "callbackName"}

    def error_ts(self) -> str:
        classes = self.d["errors"]["classes"]
        named = sorted({spec["x-ish-type"] for v in classes.values() for spec in v["details"].values() if spec.get("x-ish-type")})
        out = [BANNER, "// One error hierarchy generated from the catalogue (crates/ish-core/schemas/error-codes.json). The message is Rust's, verbatim.\n\n",
               (f'import type {{ {", ".join(named)} }} from "./types.js";\n\n' if named else ""),
               'import { encode, openEnvelope } from "./runtime.js";\n'
               'import { loadNative } from "./native.js";\n\n'
               "type JsonObject = { [key: string]: unknown };\n"
               "type Factory = (message: string, details: JsonObject) => IshError;\n"
               "/** A failure envelope as Rust's ish_ffi_envelope_normalize answers it: a non-empty code and an object of details. */\n"
               "type Failure = { error: string; code: string; details: JsonObject };\n\n"
               "/** The typed details of an error: Rust's `ish_ffi_error_details` decides which members are present, of which kind, and whether the class's required members are there. */\n"
               "function typedDetailsOf<T>(code: string, details: JsonObject): T | undefined {\n"
               "  const answer = openEnvelope(loadNative().ish_ffi_error_details(code, encode(details)) as string | null) as { details: T | null };\n"
               "  return answer.details ?? undefined;\n}\n\n",
               doc("The base of every error of the SDK: Rust's message verbatim, its stable code, its details (an object, Rust's) and, when a host callback failed, the host's own error as the cause.")
               + "export class IshError extends Error {\n  /** The stable machine code. */\n  readonly code: string | undefined;\n  /** The details object. */\n  readonly details: JsonObject;\n\n"
               "  constructor(message: string, code?: string, details?: JsonObject, cause?: Error) {\n    super(message, cause === undefined ? undefined : { cause });\n"
               "    this.name = new.target.name;\n    this.code = code;\n    this.details = Object.assign({}, details);\n  }\n\n"
               "  /** The catalogue type of the error's code (`ApprovalRequired`); `Ish` for the base error (a code the catalogue does not know). */\n  get type(): string {\n    return \"Ish\";\n  }\n\n"
               "  /** The text the error prints: Rust's message, as in every SDK. */\n  override toString(): string {\n    return this.message;\n  }\n}\n\n"]
        factories = []
        for cls, v in classes.items():
            first = v["codes"][0]
            body = []
            fields = []
            for member, spec in v["details"].items():
                ts0 = [x for x in (spec["type"] if isinstance(spec["type"], list) else [spec["type"]]) if x != "null"]
                one0 = spec.get("x-ish-type") or (self.DETAIL_TYPES[ts0[0]] if len(ts0) == 1 else "unknown")
                fields.append(f"  /** The `{member}` details member. */\n  {prop(member)}?: {one0};\n")
            if fields:
                out.append(doc(f"The details members of a {cls} error.") + f"export interface {cls}Details {{\n" + "".join(fields) + "}\n\n")
                body.append(f"  /** The typed details, as Rust decides them (an absent or mistyped member is undefined; undefined when a required member is absent). */\n  typedDetails(): {cls}Details | undefined {{\n    return typedDetailsOf<{cls}Details>(this.code as string, this.details);\n  }}\n\n")
            ctor = (f"  constructor(message: string, details?: {cls}Details) {{\n    super(message, {lit(first)}, details as unknown as JsonObject);\n  }}\n\n" if fields
                    else f"  constructor(message: string) {{\n    super(message, {lit(first)});\n  }}\n\n")
            out.append(doc(v["doc"]) + f"export class {cls}Error extends IshError {{\n" + ctor
                       + f"  override get type(): string {{\n    return {lit(cls)};\n  }}\n" + (chr(10) + "".join(body).rstrip() + chr(10) if body else "") + "}\n\n")
            for code in v["codes"]:
                factories.append(f"  {prop(code)}: (message{', details' if v['required'] else ''}) => new {cls}Error(message{', details as unknown as ' + cls + 'Details' if v['required'] else ''}),\n")
        out.append("const FACTORIES: { [code: string]: Factory } = {\n" + "".join(factories) + "};\n\n"
                   "/** The error of a code: the catalogue class of the code, or the base error. */\n"
                   "function errorOf(message: string, code: string, details: JsonObject): IshError {\n  return FACTORIES[code]?.(message, details) ?? new IshError(message, code, details);\n}\n\n"
                   "/** The typed error of a failure envelope Rust normalised: the class of its code (the base error for an unknown code), Rust's message verbatim. */\n"
                   "export function fromEnvelope(envelope: Failure, cause?: unknown): IshError {\n"
                   "  const error = errorOf(envelope.error, envelope.code, envelope.details);\n"
                   "  return Object.assign(error, { code: envelope.code, details: envelope.details }, cause === undefined ? {} : { cause });\n}\n\n"
                   "const HOST_MESSAGES: { [code: string]: string } = " + json.dumps({c: v["message"] for c, v in self.d["errors"]["host"].items()}, indent=2) + ";\n\n"
                   "/** The error of a failure the SDK raises itself (error-codes.json host_codes): the catalogue's message with its details filled in; the host library's own text is only the cause. */\n"
                   "export function hostError(code: string, details?: JsonObject, cause?: unknown): IshError {\n"
                   "  const given = Object.assign({}, details);\n"
                   "  const message = Object.entries(given).reduce((text, [name, value]) => text.replaceAll(`{${name}}`, String(value)), HOST_MESSAGES[code] as string);\n"
                   "  return fromEnvelope({ error: message, code, details: given }, cause);\n}\n\n"
                   "/**\n * The data of a success envelope, or the typed error of a failure envelope (its cause: `causeOf(details)`). `normalize` is Rust's\n"
                   " * ish_ffi_envelope_normalize: it answers an envelope whose failure always has a code and an object of details, and the catalogue's\n"
                   " * envelope_malformed envelope for a raw answer that is not an envelope (a NULL one included). The raw answer always goes through it and its\n"
                   " * answer is raised as it is: native_null when it answers no text, envelope_malformed when its answer does not parse.\n */\n"
                   "function parseEnvelope(text: string | null, normalize: (raw: string | null) => string | null, parse: (text: string) => unknown): { ok: boolean; data: unknown } & Failure {\n"
                   "  const answer = normalize(text);\n"
                   "  if (answer === null) throw hostError(\"native_null\");\n"
                   "  try {\n    return parse(answer) as { ok: boolean; data: unknown } & Failure;\n  } catch (error) {\n    throw hostError(\"envelope_malformed\", {}, error);\n  }\n}\n\n"
                   "export function openText(text: string | null, normalize: (raw: string | null) => string | null, parse: (text: string) => unknown, causeOf?: (details: JsonObject) => unknown): unknown {\n"
                   "  const envelope = parseEnvelope(text, normalize, parse);\n"
                   "  if (envelope.ok) return envelope.data ?? null;\n"
                   "  throw fromEnvelope(envelope, causeOf?.(envelope.details));\n}\n")
        return "".join(out)

    # ---- handlers ----
    def hty(self, t: dict | None) -> str:
        if t is None:
            return "void"
        return "ModelChunks" if t["k"] == "chunk_sink" else self.tty(t)

    def handlers_ts(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "// One handler type per host-callback kind: built from a blocking function (which must finish on the calling thread) or from\n"
               "// an async function (which only the async forms of the calls can wait for). Every handler also receives the cancellation token\n"
               "// of its request: Rust abandons a request with the __ish_cancel notice.\n"
               'import { Cancellation, Work, ModelChunks, construct, registerRoute, type Routable } from "./runtime.js";\n'
               'import type { HostModelRequest, ModelResponse, StorageRequest, LifecycleRequest, ToolDescriptor, HostSubagentDescriptor } from "./types.js";\n\n']
        for kind, h in kinds.items():
            n = pascal(kind) + "Handler"
            params = [(param(p["name"]), self.hty(p["type"])) for p in h["params"]]
            ret = self.hty(h["returns"])
            sig = ", ".join([f"{p}: {t}" for p, t in params] + ["cancellation: Cancellation"])
            args = ", ".join([p for p, _ in params] + ["cancellation"])
            if kind == "tool":
                route = "(ctx, name) => this.work(name, ctx.args, ctx.cancellation)"
            elif kind == "model":
                route = "(ctx) => this.work(ctx.args as HostModelRequest, construct<ModelChunks>(ModelChunks, ctx.core, ctx.id), ctx.cancellation)"
            elif kind == "storage_close":
                route = "(ctx) => this.work(ctx.cancellation)"
            else:
                route = f"(ctx) => this.work(ctx.args as {params[0][1]}, ctx.cancellation)"
            out.append(doc(h["doc"]) + f"export class {n} implements Routable {{\n"
                       f"  private constructor(\n    private readonly run: ({sig}) => {ret} | Promise<{ret}>,\n    private readonly deferred: boolean,\n  ) {{\n    registerRoute(this, {route});\n  }}\n\n"
                       f"  /** A handler that runs to completion on the calling thread. */\n  static blocking(run: ({sig}) => {ret}): {n} {{\n    return new {n}(run, false);\n  }}\n\n"
                       f"  /** An asynchronous handler: only the async forms of the calls can wait for it; a blocking call refuses it. */\n  static asynchronous(run: ({sig}) => Promise<{ret}>): {n} {{\n    return new {n}(run, true);\n  }}\n\n"
                       f"  private work({sig}): Work {{\n    return this.deferred ? Work.deferred(async () => this.run({args})) : Work.ready(this.run({args}));\n  }}\n}}\n\n")
        out.append(self.agent_handlers_ts())
        return "".join(out)

    def agent_handlers_ts(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        fields = []
        out = [doc(f"A {f['list']}: its descriptor and the handler that serves it.") + f"export interface {f['list']} {{\n  descriptor?: {f['descriptor']};\n  handler?: ToolHandler;\n}}\n\n"
               for f in ah["fields"] if f.get("list")]
        for f in ah["fields"]:
            kn = pascal(f["kind"]) + "Handler"
            ty = f"{f['list']}[]" if f.get("list") else f"{{ [name: string]: {kn} }}" if f.get("map") else kn
            given = " = []" if f.get("list") else " = {}" if f.get("map") else ""
            fields.append(doc(f["doc"], "  ") + f"  {prop(f['name'])}?: {ty}{given};\n")
        out.append(doc(ah["description"]) + "export class AgentHandlers {\n" + "".join(fields) + "}\n\n")
        return "".join(out)

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "", cancellable: bool = False) -> str:
        rq, rs = req or "unknown", self.resp_ty(resp)
        n = camel(name)
        # the operations the description declares cancellable take the one `Cancellation` as their last, optional parameter
        param, arg = (", cancellation?: Cancellation", ", cancellation") if cancellable else ("", "")
        return (doc(docs, "  ") + f"  {n}(request: {rq}{param}): {rs} {{\n    return clientCall(this, {lit(op)}, request{arg}) as {rs};\n  }}\n\n"
                + f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {rq}{param}): Promise<{rs}> {{\n    return (await clientCallAsync(this, {lit(op)}, request{arg})) as {rs};\n  }}\n\n")

    def client_ts(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"], m["cancellable"]) for m in self.d["client_methods"])
        opts = self.d["runtime"]["client"]["options"]
        assert [o["name"] for o in opts] == ["native_library"], opts
        text = BANNER + f'''import {{ Cancellation, Core, registerClient, coreOf, clientCall, clientCallAsync, clientRetain, makeCall, namesOf, withMember, handleOf, tableRoute, routeOf, fireAndForget, offload, decodeShape, Session, HandleCell, construct, type JsonObject }} from "./runtime.js";
import {{ AgentStream, AsyncDelegationFleet, AgentHttpServer, composeAgent, composeInput, streamOf, streamOfAsync }} from "./agent.js";
import {{ PersistenceStore }} from "./facades.js";
import type {{ AgentHandlers, StorageHandler, StorageCloseHandler, ToolHandler }} from "./handlers.js";
//@@TYPES@@

/** Options of `%%CLIENT%%.open`. */
export interface ClientOptions {{
  /** Path of the native ISH library to load; absent: ISH_NATIVE_LIBRARY, the library bundled with the package, the system loader. */
  native_library?: string;
}}

/** The explicit client every class and call belongs to. */
export class %%CLIENT%% {{
  private constructor(core: Core) {{
    registerClient(this, core);
  }}

  /** Opens a client (loads the native library). */
  static open(options: ClientOptions): %%CLIENT%% {{
    return new %%CLIENT%%(new Core(options.native_library));
  }}

  /** The asynchronous counterpart of `open`. */
  static async openAsync(options: ClientOptions): Promise<%%CLIENT%%> {{
    return offload(() => %%CLIENT%%.open(options));
  }}

  /** Closes the client; every later call fails with Rust's `client_closed` error. Idempotent. */
  close(): void {{
    coreOf(this).close();
  }}

  /** The asynchronous counterpart of `close`. */
  async closeAsync(): Promise<void> {{
    await offload(() => this.close());
  }}

  /** Disposes the client synchronously. */
  [Symbol.dispose](): void {{
    this.close();
  }}

  /** Disposes the client asynchronously. */
  async [Symbol.asyncDispose](): Promise<void> {{
    await this.closeAsync();
  }}

  /** Whether `close` was called. */
  isClosed(): boolean {{
    return coreOf(this).isClosed();
  }}

  /** The ABI version of the native core. */
  abiVersion(): AbiVersion {{
    const core = coreOf(this);
    core.requireOpen();
    const encoded = core.native.ish_ffi_abi_version() as number;
    return {{ major: encoded >>> 16, minor: encoded & 0xffff }};
  }}

  /** The asynchronous counterpart of `abiVersion`. */
  async abiVersionAsync(): Promise<AbiVersion> {{
    return offload(() => this.abiVersion());
  }}

{methods.rstrip()}
{self.client_agent_ts()}}}
'''
        return text.replace("//@@TYPES@@\n", self.type_imports(text))

    # ---- shapes ----
    def shape_ref(self, t: dict) -> list | str | int:
        """What a member holds, for the codec walk of shapes.ts: 0 for any JSON, scalar codes ('s','i','n','b','e'), else [kind, name or what it holds]
        (`s` a struct, `u` a union, `l` a list, `m` a map)."""
        k = t["k"]
        if k in ("list", "map"):
            return [k[0], self.shape_ref(t["of"])]
        if k == "type":
            kind = self.T[t["name"]]["kind"]
            if kind == "struct":
                return ["s", t["name"]]
            if kind == "union":
                return ["u", t["name"]]
            if kind == "enum":
                return "e"
        return {"string": "s", "integer": "i", "number": "n", "boolean": "b"}.get(k, 0)

    def shapes_ts(self) -> str:
        """The shape of every struct and union (member key -> what it holds) and the request and response of every operation: a
        typed member that is null is unset, so the SDK leaves it out of a request and reads it as absent in an answer."""
        rows, unions = [], []
        for name in sorted(self.T):
            t = self.T[name]
            if t["kind"] == "struct":
                members = {f["key"]: self.shape_ref(f["type"]) for f in t["fields"]}
                rows.append(f"  {json.dumps(name)}: {{ open: {json.dumps(bool(t['open']))}, fields: {json.dumps(members, separators=(',', ':'))} }},\n")
            elif t["kind"] == "union":
                unions.append(f"  {json.dumps(name)}: {json.dumps(t['variants'], separators=(',', ':'))},\n")
        ops = []
        for op, o in sorted(self.d["operations"].items()):
            if not o["internal"]:
                req = self.shape_ref({"k": "type", "name": o["request"]}) if o["request"] else 0
                resp = self.shape_ref({"k": "type", "name": o["response"]}) if o["response"] else 0
                ops.append(f"  {json.dumps(op)}: [{json.dumps(req)}, {json.dumps(resp)}],\n")
        return (BANNER + "// What each typed member holds, so a null member is read as unset: the SDK never sends one and never reads one.\n\n"
                "export type Ref = 0 | \"s\" | \"i\" | \"n\" | \"b\" | \"e\" | [\"s\" | \"u\", string] | [\"l\" | \"m\", Ref];\n"
                "export interface StructShape { open: boolean; fields: { [key: string]: Ref } }\n\n"
                "export const SHAPES: { [type: string]: StructShape } = {\n" + "".join(rows) + "};\n\n"
                "export const UNIONS: { [type: string]: string[] } = {\n" + "".join(unions) + "};\n\n"
                "/** The request and the response type of each operation (empty when it has none). */\n"
                "export const OPERATIONS: { [operation: string]: [Ref, Ref] } = {\n" + "".join(ops) + "};\n")

    # ---- index ----
    def index_ts(self) -> str:
        classes = self.d["errors"]["classes"]
        err_vals = ["IshError"] + [f"{c}Error" for c in classes]
        err_types = [f"{c}Details" for c, v in classes.items() if v["details"]]
        type_vals, type_only = [], []
        for name in sorted(self.T):
            t = self.T[name]
            if t["kind"] == "enum" or (t["kind"] == "struct" and t.get("string_shorthand")):
                type_vals.append(name)
            else:
                type_only.append(name)
        ah = self.d["runtime"]["agent_handlers"]
        handler_vals = [pascal(k) + "Handler" for k in self.d["runtime"]["handlers"]["kinds"]] + ["AgentHandlers"]
        handler_types = [f["list"] for f in ah["fields"] if f.get("list")]
        facade_vals, facade_types = [], []
        for f in self.d["facades"].values():
            facade_vals.append(f["name"])
            if f["constructor_fields"] or f["request_defaults"]:
                facade_types.append(f"{f['name']}Options")
        agent_vals = ["AgentStream"] + [c["name"] for c in self.d["entry_classes"]]
        lines = [
            BANNER,
            "// The ISH Harness TypeScript SDK: the typed public API over the Rust core, generated from the one SDK description\n",
            "// (sdks/generator/describe/api.json).\n",
            f'export {{ {", ".join(err_vals)} }} from "./errors.js";\n',
            (f'export type {{ {", ".join(err_types)} }} from "./errors.js";\n' if err_types else ""),
            (f'export {{ {", ".join(type_vals)} }} from "./types.js";\n' if type_vals else ""),
            (f'export type {{ {", ".join(type_only)} }} from "./types.js";\n' if type_only else ""),
            f'export {{ {", ".join(handler_vals)} }} from "./handlers.js";\n',
            f'export type {{ {", ".join(handler_types)} }} from "./handlers.js";\n',
            'export { %%CLIENT%% } from "./client.js";\n',
            'export type { ClientOptions } from "./client.js";\n',
            f'export {{ {", ".join(facade_vals)} }} from "./facades.js";\n',
            (f'export type {{ {", ".join(facade_types)} }} from "./facades.js";\n' if facade_types else ""),
            f'export {{ {", ".join(agent_vals)} }} from "./agent.js";\n',
            'export { Cancellation, ModelChunks } from "./runtime.js";\n',
        ]
        return "".join(lines)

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
            "files": ["dist", *(lib.bundled_relative(s, a) for s, a in lib.SHIPPED), "README.md", "LICENSE"],
            "scripts": {"build": "tsc -p tsconfig.json", "build:native": "node scripts/build-native.mjs", "check:package": "node scripts/verify-package.mjs",
                        "prepack": "npm run check:package", "typecheck": "tsc -p tsconfig.json --noEmit", "typecheck:tests": "tsc -p test/tsconfig.json",
                        "test": "npm run build && npm run typecheck:tests && node --test --test-concurrency=1 test/*.test.mjs"},
            "engines": {"node": ">=22"}, "dependencies": {"koffi": "^3.3.8"},
            "devDependencies": {"@types/node": "^22.20.5", "typescript": "^5.9.3"},
        }
        return json.dumps(pkg, indent=2) + "\n"

    def tsconfig_json(self) -> str:
        cfg = {"compilerOptions": {"target": "ES2022", "lib": ["ES2022", "ESNext.Disposable"], "module": "NodeNext", "moduleResolution": "NodeNext", "rootDir": "src", "outDir": "dist",
                                   "declaration": True, "stripInternal": True, "strict": True, "skipLibCheck": True}, "include": ["src/**/*.ts"]}
        return json.dumps(cfg, indent=2) + "\n"


def _render_files(description: dict, header_text: str) -> dict[str, str]:
    e = Emitter(description)
    runtime = (HERE / "typescript" / "runtime.ts").read_text(encoding="utf-8")
    close_op = description["handle_kinds"]["persistence"]["close"]
    runtime = runtime.replace("@@CLOSE_OP@@", close_op).replace("@@REQUIRE_OP@@", "host.state.require").replace("@@BLOCKING_MASK@@", str(description["runtime"]["session"]["blocking_call_mask"]))
    return {
        "src/native.ts": native_ts(description, header_text),
        "src/runtime.ts": BANNER + runtime,
        "src/errors.ts": e.error_ts(),
        "src/types.ts": e.types_ts(),
        "src/shapes.ts": e.shapes_ts(),
        "src/handlers.ts": e.handlers_ts(),
        "src/client.ts": e.client_ts(),
        "src/facades.ts": e.facades_ts(),
        "src/agent.ts": e.agent_ts(),
        "src/index.ts": e.index_ts(),
        "package.json": e.package_json(),
        "tsconfig.json": e.tsconfig_json(),
    }


def render_files(description: dict, header_text: str) -> dict[str, str]:
    result = _render_files(description, header_text)
    return resolve(description, result)
