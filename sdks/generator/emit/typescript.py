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

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library as lib  # noqa: E402

HERE = Path(__file__).resolve().parent


class Emitter(ClassesMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]

    # ---- types ----
    # The public function types come from describe/runtime.json `functions`: a plain function of each signature.
    def fn_ty(self, signature: str, is_async: bool = False) -> str:
        sig = self.d["runtime"]["functions"]["kinds"][signature]

        def one(t: dict) -> str:
            k = t["k"]
            return {"cancellation": "Cancellation", "chunk_sink": "ModelChunks", "json_object": "JsonObject", "json": "unknown"}.get(k) or self.tty(t)

        params = ", ".join(f"{param(p['name'])}: {one(p['type'])}" for p in sig["params"])
        ret = "void" if sig["returns"] is None else one(sig["returns"])
        if sig.get("awaitable"):  # called on the event loop for as long as the object lives: an async function serves it as well
            return f"({params}) => {ret} | Promise<{ret}>"
        return f"({params}) => {'Promise<' + ret + '>' if is_async else ret}"

    def tty(self, t: dict) -> str:
        k = t["k"]
        if k == "integer":
            return "number | bigint"
        if k == "number":
            return "number"
        if k == "bytes":
            return "Uint8Array"
        if k == "json_object":
            return "JsonObject"
        if k == "list":
            inner = self.tty(t["of"])
            return f"({inner})[]" if "|" in inner or "=>" in inner else f"{inner}[]"
        if k == "map":
            return f"{{ [key: string]: {self.tty(t['of'])} }}"
        if k == "class":
            return t["name"]
        if k not in ("string", "boolean", "json") and self.T.get(t.get("name"), {}).get("public") is False:
            return "JsonObject"  # a type no SDK exposes: the internal layer holds it as plain JSON
        return {"string": "string", "boolean": "boolean", "json": "unknown"}.get(k) or t["name"]

    def host_ty(self, h: dict, name: str = "") -> str:
        """The type of a host member (a function, a list of tools or subagents, a cancellation)."""
        kind = h["kind"]
        if kind == "cancellation":
            return "Cancellation"
        if kind == "tools":
            return "Tool[]"
        if kind == "subagents":
            return "Subagent[]"
        fn = self.fn_ty(h["signature"], name.startswith("async_"))
        return f"{{ [name: string]: {fn} }}" if kind == "functions_by_name" else fn

    def member_ty(self, f: dict) -> str:
        """The public type of a member of a struct or a class: the class of a handle member, the function of a host member."""
        if f.get("host"):
            return self.host_ty(f["host"], f["name"])
        h = f.get("handle")
        if h:
            return f"{h['class']}[]" if h.get("list") else h["class"]
        return self.tty(f["type"])

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(TypeScript type, optional) of one member: null and unset are the same thing, so the type never admits null.
        A member Rust requires is not optional; Rust refuses a missing one all the same (invalid_argument)."""
        return self.member_ty(f), f.get("render", "optional") != "required"

    def resp_ty(self, name: str | None) -> str:
        if name and self.T.get(name, {}).get("public") is False:
            return "JsonObject"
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
                if t.get("public") is not False:
                    out.append(self.struct_ts(t))
            else:
                out.append(doc(t["doc"]) + f"export type {name} = {' | '.join(t['variants'])};\n\n")
        body = "".join(out)
        return body.replace(BANNER + "// The request", BANNER + self.types_imports(body) + "// The request", 1)

    def types_imports(self, body: str) -> str:
        code = re.sub(r"/\*.*?\*/", "", body, flags=re.S)
        used = sorted({w for w in re.findall(r"(?<![\w.])[A-Z][A-Za-z0-9]*", code) if w in self.d["classes"] and not self.d["classes"][w]["internal"]})
        runtime = [w for w in ("Cancellation", "JsonObject", "ModelChunks") if re.search(rf"(?<![\w.]){w}\b", code)]
        return ((f'import type {{ {", ".join(used)} }} from "./classes.js";\n' if used else "")
                + (f'import type {{ {", ".join(runtime)} }} from "./runtime.js";\n' if runtime else "")
                + ('import { checkMembers, hideSecrets } from "./runtime.js";\n' if "checkMembers(" in body else "") + "\n")

    def enum_ts(self, t: dict) -> str:
        n = t["name"]
        consts = self.enum_consts(t)
        union = " | ".join([lit(v) for _, v in consts] + ["(string & {})"])  # every enum is an open string value: Rust accepts any string, the literals are for autocomplete
        body = ", ".join(f"{c}: {lit(v)}" for c, v in consts)
        return doc(t["doc"]) + f"export type {n} = {union};\n{doc('The values of ' + n + ': any string is accepted wherever the type is; the constants name the values Rust knows.')}export const {n} = {{ {body} }} as const;\n\n"

    def struct_ts(self, t: dict) -> str:
        internal = "\n" if t.get("public") is False else ""
        lines = [doc(t["doc"]), f"{internal}export interface {t['name']} {{\n"]
        held = {f["name"] for f in t["fields"] if f.get("handle") or f.get("host")}
        for f in t["fields"]:
            if f.get("shown") is False:
                continue  # filled by the SDK (a handle): never caller-facing; internal code reads it through `filled`
            ty, optional = self.field_ty(t, f)
            # A member the public API holds as a class or a function is named as the description names it; the others as the wire does,
            # unless that name is a class or function member's (`subagents`: the host list, beside the definitions the wire calls `subagents`).
            wire = f.get("key") or f["name"]
            member = f["name"] if f.get("handle") or f.get("host") or (wire in held and wire != f["name"]) else wire
            lines.append(doc(f["doc"], "  ") + f"  {prop(member)}{'?' if optional else ''}: {ty};\n")
        if t.get("extra") == "send":
            lines.append("  /** Members this SDK version does not know, sent as given. */\n  extra?: Record<string, unknown>;\n")
        lines.append("}\n\n")
        if t.get("string_shorthand"):
            n, member = t["name"], t["string_shorthand"]
            secret = [f.get("key") or f["name"] for f in t["fields"] if f.get("secret")]
            lines.append(f"export class {n} {{\n  /** The value of the members given. Rust refuses a value that is no object of members, and a member it does not know (`extra` holds one). */\n"
                         f"  constructor(members?: {n}) {{\n    checkMembers({lit(n)}, {lit(snake_words(n))}, members);\n    return Object.create(new.target.prototype, Object.getOwnPropertyDescriptors(Object(members)));\n  }}\n\n"
                         f"  /** The value naming only its `{member}` (the schema's string shorthand): Rust resolves the rest. */\n"
                         f"  static fromName(value: string): {n} {{\n    return new {n}({{ {member}: value }});\n  }}\n}}\nhideSecrets({n}, {json.dumps(secret)});\n\n")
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
               'import { loadedNative, loadNative } from "./native.js";\n\n'
               "type JsonObject = { [key: string]: unknown };\n"
               "type Factory = (message: string, details: JsonObject) => IshError;\n"
               "/** A failure envelope as Rust's ish_ffi_envelope_normalize answers it: a non-empty code and an object of details. */\n"
               "type Failure = { error: string; code: string; details: JsonObject };\n\n"
               "/** The typed details of an error: Rust's `ish_ffi_error_details` decides which members are present, of which kind, and whether the class's required members are there. */\n"
               "function typedDetailsOf<T>(code: string, details: JsonObject): T | undefined {\n"
               "  const native = loadedNative();\n  if (native === undefined) return undefined;\n  const answer = openEnvelope(native.ish_ffi_error_details(code, encode(details)) as string | null) as { details: T | null };\n"
               "  return answer.details ?? undefined;\n}\n\n",
               doc("The base of every error of the SDK: Rust's message verbatim, its stable code, its details (an object, Rust's) and, when a host callback failed, the host's own error as the cause.")
               + "export class IshError extends Error {\n  /** The stable machine code; absent on an error that has none (Rust's root error takes an optional code). */\n  readonly code: string | undefined;\n  /** The details object. */\n  readonly details: JsonObject;\n\n"
               "  constructor(message: string, code: string | undefined, details: JsonObject, cause?: Error) {\n    super(message, cause === undefined ? undefined : { cause });\n"
               "    this.name = new.target.name;\n    this.code = code;\n    this.details = details;\n  }\n\n"
               "  /** The catalogue type of the error's code (`ApprovalRequired`); `Ish` for the base error (a code the catalogue does not know). */\n  get type(): string {\n    return \"Ish\";\n  }\n\n"
               "  /** The text the error prints: Rust's message, as in every SDK. */\n  override toString(): string {\n    return this.message;\n  }\n}\n\n"]
        factories = []
        detailed: list[tuple[list[str], str]] = []
        for cls, v in classes.items():
            first = v["codes"][0]
            body = []
            fields = []
            for member, spec in v["details"].items():
                ts0 = [x for x in (spec["type"] if isinstance(spec["type"], list) else [spec["type"]]) if x != "null"]
                one0 = spec.get("x-ish-type") or (self.DETAIL_TYPES[ts0[0]] if len(ts0) == 1 else "unknown")
                if spec.get("x-ish-list") and spec.get("x-ish-type"):
                    one0 += "[]"
                fields.append(f"  /** The `{member}` details member. */\n  {prop(member)}?: {one0};\n")
            if fields:
                out.append(doc(f"The details members of a {cls} error.") + f"export type {cls}Details = {{\n" + "".join(fields) + "};\n\n")
                body.append(f"  /** The details of the error, typed: Rust decides which members are present and of which kind (a member that is absent or of another kind is undefined). */\n  declare readonly details: {cls}Details;\n")
                detailed.append((v["codes"], cls))
            ctor = (f"  constructor(message: string, details: {cls}Details) {{\n    super(message, {lit(first)}, details as unknown as JsonObject);\n  }}\n\n" if fields
                    else f"  constructor(message: string) {{\n    super(message, {lit(first)}, {{}});\n  }}\n\n")
            out.append(doc(v["doc"]) + f"export class {cls}Error extends IshError {{\n" + ctor
                       + f"  override get type(): string {{\n    return {lit(cls)};\n  }}\n" + (chr(10) + "".join(body).rstrip() + chr(10) if body else "") + "}\n\n")
            for code in v["codes"]:
                factories.append(f"  {prop(code)}: (message{', details' if v['details'] else ''}) => new {cls}Error(message{', details as unknown as ' + cls + 'Details' if v['details'] else ''}),\n")
        coded = sorted(code for codes, _ in detailed for code in codes)
        out.append("const FACTORIES: { [code: string]: Factory } = {\n" + "".join(factories) + "};\n\n"
                   "/** The codes whose error class types its details. */\nconst DETAILED = new Set<string>(" + json.dumps(coded) + ");\n\n"
                   "/** The error of a code: the catalogue class of the code; a code outside the catalogue is the catalogue's malformed envelope (no fallback class). */\n"
                   "function errorOf(message: string, code: string, details: JsonObject): IshError {\n  const factory = FACTORIES[code];\n  return factory === undefined ? hostError(\"envelope_malformed\", {}, new Error(`code ${code} is not in the catalogue`)) : factory(message, details);\n}\n\n"
                   "/** The `cause` member of an error: the failure it came from, when there is one. */\nfunction causeMember(cause: unknown): { cause?: unknown } {\n  return cause === undefined ? {} : { cause };\n}\n\n"
                   "/** The typed error of a failure envelope Rust normalised: the class of its code (the catalogue's malformed envelope for a code outside the catalogue), Rust's message verbatim. */\n"
                   "export function fromEnvelope(envelope: Failure, cause?: unknown): IshError {\n"
                   "  const error = errorOf(envelope.error, envelope.code, envelope.details);\n  if (!Object.hasOwn(FACTORIES, envelope.code)) return error;\n"
                   "  const typed = DETAILED.has(envelope.code) ? typedDetailsOf<JsonObject>(envelope.code, envelope.details) : undefined;\n"
                   "  return Object.assign(error, { code: envelope.code, details: typed ?? envelope.details }, causeMember(cause));\n}\n\n"
                   "/** The error of a failure the SDK raises itself (error-codes.json host_codes): Rust's own failure envelope of the code (ish_ffi_host_error fills the message from the details), opened as every envelope is; the host library's own text is only the cause. */\n"
                   "export function hostError(code: string, details?: JsonObject, cause?: unknown): IshError {\n"
                   "  const native = loadNative();\n"
                   "  const envelope = envelopeOf(native.ish_ffi_host_error(code, details === undefined ? null : encode(details)) as string | null, (raw) => native.ish_ffi_envelope_normalize(raw) as string | null, JSON.parse);\n"
                   "  return fromEnvelope(envelope, cause);\n}\n\n"
                   "/**\n * The data of a success envelope, or the typed error of a failure envelope (its cause: `causeOf(details)`). `normalize` is Rust's\n"
                   " * ish_ffi_envelope_normalize: it answers an envelope whose failure always has a code and an object of details, and the catalogue's\n"
                   " * envelope_malformed envelope for a raw answer that is not an envelope (a NULL one included). The raw answer always goes through it and its\n"
                   " * answer is raised as it is: native_null when it answers no text, envelope_malformed when its answer does not parse.\n */\n"
                   "function envelopeOf(text: string | null, normalize: (raw: string | null) => string | null, parse: (text: string) => unknown): { ok: boolean; data: unknown } & Failure {\n"
                   "  const answer = normalize(text);\n"
                   "  if (answer === null) throw hostError(\"native_null\");\n"
                   "  try {\n    return parse(answer) as { ok: boolean; data: unknown } & Failure;\n  } catch (error) {\n    throw hostError(\"envelope_malformed\", {}, error);\n  }\n}\n\n"
                   "export function openText(text: string | null, normalize: (raw: string | null) => string | null, parse: (text: string) => unknown, causeOf?: (details: JsonObject) => unknown): unknown {\n"
                   "  const envelope = envelopeOf(text, normalize, parse);\n"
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
               'import type { HostModelRequest, ModelResponse, StorageRequest, LifecycleRequest } from "./types.js";\nimport type { JsonObject } from "./runtime.js";\n\n']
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
        return "".join(out)

    # ---- the internal operation layer ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "", cancellable: bool = False) -> str:
        rq, rs = self.resp_ty(req) if req else "unknown", self.resp_ty(resp)
        n = camel(name)
        # the operations the description declares cancellable take the one `Cancellation` as their last, optional parameter
        param, arg = (", cancellation?: Cancellation", ", cancellation") if cancellable else ("", "")
        return (doc(docs, "  ") + f"  {n}(request: {rq}{param}): {rs} {{\n    return callOp({lit(op)}, request{arg}) as {rs};\n  }}\n\n"
                + f"  /** The asynchronous counterpart of `{n}`. */\n  async {n}Async(request: {rq}{param}): Promise<{rs}> {{\n    return (await callOpAsync({lit(op)}, request{arg})) as {rs};\n  }}\n\n")

    def operations_ts(self) -> str:
        """The typed operation layer: one method per operation, each taking its request object. It is what the generated classes, the
        kernels and the conformance runners are built on; it is not exported by the package."""
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"], m["cancellable"]) for m in self.d["operation_methods"])
        text = BANNER + f'''import {{ Cancellation, callOp, callOpAsync, type JsonObject }} from "./runtime.js";
//@@TYPES@@

/** One method per operation of the Rust core, each taking its request object (the layer under the public classes). */
export class Operations {{
{methods.rstrip()}
}}

/** The operation layer of the process. */
export const operations = new Operations();
'''
        return text.replace("//@@TYPES@@\n", self.type_imports(text))

    def type_imports(self, text: str) -> str:
        """`import type { ... } from "./types.js"` of exactly the schema types a module's text names (outside strings and comments)."""
        code = re.sub(r"/\*.*?\*/|//[^\n]*", "", text, flags=re.S)
        code = re.sub(r'"(?:[^"\\\n]|\\.)*"|`(?:[^`\\]|\\.)*`', '""', code)
        used = sorted({w for w in re.findall(r"(?<![\w.])[A-Z][A-Za-z0-9]*", code) if w in self.T and self.T[w].get("public") is not False})
        return "import type { " + ", ".join(used) + ' } from "./types.js";\n' if used else ""

    def class_imports(self, text: str, own: str = "") -> str:
        """`import type { ... } from "./classes.js"` of the classes a module's text names."""
        code = re.sub(r"/\*.*?\*/|//[^\n]*", "", text, flags=re.S)
        code = re.sub(r'"(?:[^"\\\n]|\\.)*"|`(?:[^`\\]|\\.)*`', '""', code)
        used = sorted({w for w in re.findall(r"(?<![\w.])[A-Z][A-Za-z0-9]*", code) if w in self.d["classes"] and w != own})
        return "import type { " + ", ".join(used) + ' } from "./classes.js";\n' if used else ""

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
        return {"string": "s", "integer": "i", "number": "n", "boolean": "b", "bytes": "y"}.get(k, 0)

    def shapes_ts(self) -> str:
        """The shape of every struct and union (member key -> what it holds) and the request and response of every operation: a
        typed member that is null is unset, so the SDK leaves it out of a request and reads it as absent in an answer."""
        rows, unions, union_rows = [], [], []
        for name in sorted(self.T):
            t = self.T[name]
            if t["kind"] == "struct":
                members = {f["key"]: self.shape_ref(f["type"]) for f in t["fields"]}
                route = {f["key"]: ("hidden" if f.get("shown") is False else "known") for f in t["fields"]}
                sent = [f["key"] for f in t["fields"] if f.get("null_sent")]
                unset = [f["key"] for f in t["fields"] if f.get("empty_unset")]
                secret = [f["key"] for f in t["fields"] if f.get("secret")]
                rows.append(f"  {json.dumps(name)}: {{ open: {json.dumps(bool(t['open']))}, keep: {json.dumps(t.get('extra') == 'keep')}, fields: {json.dumps(members, separators=(',', ':'))}"
                            + f", route: {json.dumps(route, separators=(',', ':'))}{f', sent: {json.dumps(sent)}' if sent else ''}{f', unset: {json.dumps(unset)}' if unset else ''}{f', secret: {json.dumps(secret)}' if secret else ''} }},\n")
            elif t["kind"] == "union":
                fields: dict = {}
                sent = []
                plain: dict = {}
                for variant in t["variants"]:
                    for f in self.T[variant]["fields"]:
                        shape = self.shape_ref(f["type"])
                        if fields.setdefault(f["key"], shape) != shape:
                            raise SystemExit(f"union {name}: the member {f['key']} has two shapes in its variants")
                        if f.get("null_sent") and f["key"] not in sent:
                            sent.append(f["key"])
                        if plain.setdefault(f["key"], bool(f.get("empty_unset"))) != bool(f.get("empty_unset")):
                            raise SystemExit(f"union {name}: the member {f['key']} is plain text in one variant and not in another")
                unset = [key for key, is_plain in plain.items() if is_plain]
                union_rows.append(f"  {json.dumps(name)}: {{ open: false, keep: false, route: {{}}, fields: {json.dumps(fields, separators=(',', ':'))}"
                                  + f"{f', sent: {json.dumps(sent)}' if sent else ''}{f', unset: {json.dumps(unset)}' if unset else ''} }},\n")
                unions.append(f"  {json.dumps(name)}: {json.dumps(t['variants'], separators=(',', ':'))},\n")
        ops = []
        for op, o in sorted(self.d["operations"].items()):
            if not o["internal"]:
                req = self.shape_ref({"k": "type", "name": o["request"]}) if o["request"] else 0
                resp = self.shape_ref({"k": "type", "name": o["response"]}) if o["response"] else 0
                ops.append(f"  {json.dumps(op)}: [{json.dumps(req)}, {json.dumps(resp)}],\n")
        return (BANNER + "// What each typed member holds, so a null member is read as unset: the SDK never sends one and never reads one.\n\n"
                "export type Ref = 0 | \"s\" | \"i\" | \"n\" | \"b\" | \"e\" | \"y\" | [\"s\" | \"u\", string] | [\"l\" | \"m\", Ref];\n"
                "// `sent`: the required any-JSON members, always sent (null as JSON null); every other typed member that is null is left out.\n"
                "// `unset`: the plain text members, not set while they hold the empty string, which is never sent.\n"
                "export interface StructShape { open: boolean; keep: boolean; route: { [key: string]: string }; fields: { [key: string]: Ref }; sent?: string[]; unset?: string[]; secret?: string[] }\n\n"
                "export const SHAPES: { [type: string]: StructShape } = {\n" + "".join(rows) + "};\n\n"
                "export const UNIONS: { [type: string]: string[] } = {\n" + "".join(unions) + "};\n\n"
                "/** The fields of every union: its variants' fields in one table (the generator checks that a key two variants hold has one shape). */\n"
                "export const UNION_SHAPES: { [type: string]: StructShape } = {\n" + "".join(union_rows) + "};\n\n"
                "/** The request and the response type of each operation (empty when it has none). */\n"
                "export const OPERATIONS: { [operation: string]: [Ref, Ref] } = {\n" + "".join(ops) + "};\n")

    # ---- index and namespaces ----
    def public_classes(self) -> list[str]:
        return [n for n, c in self.d["classes"].items() if not c["internal"]]

    def top_split(self) -> tuple[list[str], list[str], list[str], list[str]]:
        """The 53 top-level names by what they are: (classes, enum values, types, runtime names)."""
        classes, enums, types_, runtime = [], [], [], []
        for n in self.d["namespaces"]["top"]:
            if n in self.d["classes"]:
                classes.append(n)
            elif n in self.T:
                (enums if self.T[n]["kind"] == "enum" else types_).append(n)
            else:
                runtime.append(n)
        return classes, enums, types_, runtime

    def api_types_ts(self) -> str:
        """`types`: every public type that is not a top-level name (enums keep their value object)."""
        enums, rest = [], []
        for n in self.d["namespaces"]["types"]:
            (enums if self.T[n]["kind"] == "enum" else rest).append(n)
        return (BANNER + "// The public data types: request options, responses and the records they hold. Top-level types are exported by the package itself.\n"
                + (f'export {{ {", ".join(enums)} }} from "./types.js";\n' if enums else "")
                + (f'export type {{ {", ".join(rest)} }} from "./types.js";\n' if rest else ""))

    def errors_ts(self) -> str:
        classes = self.d["errors"]["classes"]
        vals = ["IshError"] + [f"{c}Error" for c in classes]
        types_ = [f"{c}Details" for c, v in classes.items() if v["details"]]
        return (BANNER + "// Every error class of the SDK: Rust's message verbatim, its stable code and its typed details.\n"
                f'export {{ {", ".join(vals)} }} from "./error-core.js";\n' + (f'export type {{ {", ".join(types_)} }} from "./error-core.js";\n' if types_ else ""))

    def index_ts(self) -> str:
        classes, enums, types_, runtime = self.top_split()
        assert set(runtime) <= {"Cancellation", "ModelChunks"}, runtime
        valued = {n for n in types_ if self.T[n].get("string_shorthand")}  # a type with a constructor of its own is a value as well
        inits = sorted(self.init_name(n) for n, c in self.d["classes"].items()
                       if c["kind"] == "handle" and c.get("constructible") and not c.get("internal") and (c.get("creator") or {}).get("kind") in ("operation", "entry")
                       and any(not m.get("positional") and not m.get("host") for m in c.get("members", [])))
        lines = [
            BANNER,
            "// The ISH Harness TypeScript SDK: the typed public API over the Rust core, generated from the one SDK description\n",
            "// (sdks/generator/describe/api.json). There is no client: the native library loads on first use.\n",
            f'export {{ {", ".join(sorted(classes))} }} from "./classes.js";\n',
            (f'export type {{ {", ".join(inits)} }} from "./classes.js";\n' if inits else ""),
            (f'export {{ {", ".join(enums)} }} from "./types.js";\n' if enums else ""),
            (f'export type {{ {", ".join(t for t in types_ if t not in valued)} }} from "./types.js";\n' if types_ else ""),
            (f'export {{ {", ".join(sorted(valued))} }} from "./types.js";\n' if valued else ""),
            f'export {{ {", ".join(sorted(runtime))} }} from "./runtime.js";\n',
            'export * as types from "./api-types.js";\n',
            'export * as errors from "./errors.js";\n',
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
            "exports": {".": {"types": "./dist/index.d.ts", "import": "./dist/index.js"},
                        "./types": {"types": "./dist/api-types.d.ts", "import": "./dist/api-types.js"},
                        "./errors": {"types": "./dist/errors.d.ts", "import": "./dist/errors.js"}},
            "files": ["dist", *(lib.bundled_relative(s, a) for s, a in lib.SHIPPED), "README.md", "LICENSE"],
            "scripts": {"build": "tsc -p tsconfig.json", "build:native": "node scripts/build-native.mjs", "check:package": "node scripts/verify-package.mjs",
                        "prepack": "npm run check:package", "typecheck": "tsc -p tsconfig.json --noEmit", "typecheck:tests": "tsc -p test/tsconfig.json",
                        "test": "npm run build && npm run typecheck:tests && node --test --test-concurrency=1 test/*.test.mjs"},
            "engines": {"node": ">=22"}, "dependencies": {"koffi": "~3.3.8"},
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
    runtime = runtime.replace("@@CLOSE_OP@@", close_op).replace("@@RELEASE_OP@@", description["runtime"]["finalizers"]["operation"]).replace("@@REQUIRE_OP@@", "host.state.require").replace("@@BLOCKING_MASK@@", str(description["runtime"]["session"]["blocking_call_mask"])).replace("@@MAX_DEPTH@@", str(description["runtime"]["json_codec"]["max_depth"])).replace("@@REDACTED@@", description["runtime"]["debug_text"]["placeholder"])
    return {
        "src/native.ts": native_ts(description, header_text),
        "src/runtime.ts": BANNER + runtime,
        "src/error-core.ts": e.error_ts(),
        "src/errors.ts": e.errors_ts(),
        "src/types.ts": e.types_ts(),
        "src/api-types.ts": e.api_types_ts(),
        "src/shapes.ts": e.shapes_ts(),
        "src/handlers.ts": e.handlers_ts(),
        "src/operations.ts": e.operations_ts(),
        "src/classes.ts": e.classes_ts(),
        "src/index.ts": e.index_ts(),
        "package.json": e.package_json(),
        "tsconfig.json": e.tsconfig_json(),
    }


def render_files(description: dict, header_text: str) -> dict[str, str]:
    return _render_files(description, header_text)
