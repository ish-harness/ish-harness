"""Java emitter: the Java SDK, generated from the one SDK description (sdks/generator/describe/api.json) and ish.h.

Emits the package io.github.ishharness (sdks/java): the typed public API (records with plain constructors, open enums, unions, one exception
hierarchy, handler types, the client, 50 facades, entry classes, the agent entry points and the stream) plus the runtime the
description specifies as data (JSON codec, completion session, native token, handle cell, library loader) and the generated FFM
binding over the C ABI. No line of the SDK is hand-written. Python stdlib only.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

from java_classes import ClassesMixin
from java_native import native_java
from java_util import BANNER, PKG, SCALARS, camel, const_name, constructors, getter, ident, javadoc, lit, pascal, setter
from client_name import resolve, resolve_text

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library  # noqa: E402

HERE = Path(__file__).resolve().parent
RUNTIME_FILES = ("Cancellation", "Json", "Session", "Calls", "HandleCell", "ModelChunks", "Kernel")

HEAD = BANNER + f"package {PKG};\n\n"
TYPE_IMPORTS = "import com.fasterxml.jackson.databind.JsonNode;\nimport com.fasterxml.jackson.databind.node.ObjectNode;\nimport java.util.*;\n\n"


def _library_lookup(text: str) -> str:
    """Kernel.java with the one native-library lookup (targets/native_library.py) filled in."""
    quoted = lambda mapping: ", ".join(f'"{k}", "{v}"' for k, v in mapping.items())
    bundled = {f"{s}-{a}": native_library.bundled_relative(s, a) for s, a in native_library.PLATFORMS}
    tables = (f"  private static final Map<String, String> FILES = Map.of({quoted(native_library.FILES)});\n"
              f"  private static final Map<String, String> BUNDLED = Map.of(\n      {quoted(bundled)});\n"
              f"  private static final Map<String, String> ARCHITECTURES = Map.of({quoted(native_library.ARCHITECTURES)});")
    return text.replace("%%LOOKUP%%", native_library.comment("").replace("\n", "\n * ").strip()).replace("%%TABLES%%", tables)


class Emitter(ClassesMixin):
    def __init__(self, d: dict, header_text: str):
        self.d = d
        self.header = header_text
        self.T = d["types"]
        self.unions = {n: t for n, t in self.T.items() if t["kind"] == "union"}
        self.variant_of: dict[str, list[str]] = {}
        for n, t in self.unions.items():
            for v in t["variants"]:
                self.variant_of.setdefault(v, []).append(n)

    # ---- type mapping ----
    def jty(self, t: dict) -> str:
        k = t["k"]
        if k in SCALARS:
            return SCALARS[k]
        if k == "list":
            return f"List<{self.jty(t['of'])}>"
        if k == "map":
            return f"Map<String, {self.jty(t['of'])}>"
        if k == "type":
            return t["name"]
        raise SystemExit(f"type {t}")

    def enc(self, t: dict) -> str:
        """Java expression of the Function<T, JsonNode> that encodes a value of type t."""
        k = t["k"]
        if k == "string":
            return "Json::str"
        if k == "integer":
            return "Json::integer"
        if k == "number":
            return "Json::real"
        if k == "boolean":
            return "Json::bool"
        if k == "json":
            return "Json::same"
        if k == "list":
            return f"Json.listOf({self.enc(t['of'])})"
        if k == "map":
            return f"Json.mapOf({self.enc(t['of'])})"
        n = t["name"]
        return f"Unions::encode{n}" if n in self.unions else f"{n}::encode"

    def dec(self, t: dict) -> str:
        k = t["k"]
        if k == "string":
            return "Json::asString"
        if k == "integer":
            return "Json::asLong"
        if k == "number":
            return "Json::asDouble"
        if k == "boolean":
            return "Json::asBool"
        if k == "json":
            return "Json::asJson"
        if k == "list":
            return f"Json.readList({self.dec(t['of'])})"
        if k == "map":
            return f"Json.readMap({self.dec(t['of'])})"
        n = t["name"]
        return f"Unions::decode{n}" if n in self.unions else f"{n}::decode"

    def dec_call(self, t: dict, arg: str) -> str:
        """Java expression decoding the JSON node `arg` as type t."""
        if t["k"] == "type":
            n = t["name"]
            return f"Unions.decode{n}({arg})" if n in self.unions else f"{n}.decode({arg})"
        return f"{self.dec(t)}.apply({arg})"

    def is_optional(self, struct: dict, f: dict) -> bool:
        return bool(struct.get("all_optional")) or not f["required"] or f["nullable"]

    def comp_type(self, struct: dict, f: dict) -> str:
        return self.jty(f["type"])

    # ---- types ----
    def type_files(self) -> dict[str, str]:
        out = {}
        for name, t in self.T.items():
            if t["kind"] == "enum":
                out[f"{name}.java"] = self.enum_java(t)
            elif t["kind"] == "struct":
                out[f"{name}.java"] = self.struct_java(t)
            else:
                out[f"{name}.java"] = self.union_java(t)
        out["Unions.java"] = self.unions_java()
        return out

    def enum_java(self, t: dict) -> str:
        n = t["name"]
        consts, seen = [], set()
        for v in t["values"]:
            c = const_name(v["name"])
            while c in seen:
                c += "_"
            seen.add(c)
            consts.append(f"  public static final {n} {c} = new {n}({lit(v['value'])});\n")
        return (HEAD + TYPE_IMPORTS + javadoc(t["doc"] or f"The {n} value type: any string is accepted and Rust validates it.") +
                f"@com.fasterxml.jackson.databind.annotation.JsonSerialize(converter = {n}.Encoding.class)\npublic record {n}(String value) {{\n{''.join(consts)}\n  /** An enum value: any text is accepted; Rust validates it. */\n  public {n}(String value) {{\n    this.value = value;\n  }}\n\n  static JsonNode encode({n} value) {{\n    return Json.str(value.value());\n  }}\n\n  /** Writes this type as the JSON the SDK sends, wherever a Jackson mapper meets it (a handler's result, a host's own serialization). */\n  static final class Encoding extends com.fasterxml.jackson.databind.util.StdConverter<{n}, JsonNode> {{\n    @Override\n    public JsonNode convert({n} value) {{\n      return encode(value);\n    }}\n  }}\n\n"
                f"  static {n} decode(JsonNode node) {{\n    return new {n}(Json.asString(node));\n  }}\n}}\n")

    def union_java(self, t: dict) -> str:
        n = t["name"]
        return HEAD + javadoc(t["doc"]) + f"public sealed interface {n} permits {', '.join(t['variants'])} {{}}\n"

    def unions_java(self) -> str:
        parts = [HEAD + TYPE_IMPORTS + "import java.util.function.Function;\n\n/** The codecs of the union types: encoding by the variant, decoding by asking Rust (`ish_ffi_union_variant`). */\nfinal class Unions {\n  private Unions() {}\n\n"]
        for n, t in self.unions.items():
            rows = ",\n      ".join(f"{v}.class, value -> {v}.encode(({v}) value)" for v in t["variants"])
            table = ",\n      ".join(f"{lit(v)}, {v}::decode" for v in t["variants"])
            parts.append(f"  private static final Map<Class<?>, Function<Object, JsonNode>> {n.upper()}_ENCODERS = Map.of(\n      {rows});\n\n"
                         f"  private static final Map<String, Function<JsonNode, {n}>> {n.upper()}_DECODERS = Map.of(\n      {table});\n\n"
                         f"  static JsonNode encode{n}({n} value) {{\n    return Json.encodeUnion({n.upper()}_ENCODERS, value);\n  }}\n\n"
                         f"  static {n} decode{n}(JsonNode node) {{\n    return Json.decodeRustVariant({lit(n)}, {n.upper()}_DECODERS, node);\n  }}\n\n")
        return "".join(parts).rstrip() + "\n}\n"

    def struct_java(self, t: dict) -> str:
        n = t["name"]
        comps: list[tuple[str, str, bool, dict | None]] = []  # (java type, name, optional, field)
        for f in t["fields"]:
            comps.append((self.comp_type(t, f), ident(f["name"]), self.is_optional(t, f), f))
        has_extra = bool(t["open"] and not t.get("union_member"))
        if has_extra:
            comps.append(("Map<String, JsonNode>", "extra", True, None))
        known = [f["key"] for f in t["fields"]]
        implements = f" implements {', '.join(self.variant_of[n])}" if n in self.variant_of else ""
        body = []
        if has_extra:
            body.append(f"  private static final Set<String> KNOWN = Set.of({', '.join(lit(k) for k in known)});\n\n")
        cdefs = []
        for ty, name, opt, f in comps:
            if f is None:
                cdefs.append((ty, name, "Members this SDK version does not know, kept as given.", "null"))
            else:
                cdefs.append((ty, name, f["doc"], "null" if opt else None))
        wire = {f["key"]: f for f in t["fields"]}
        order = [ident(wire[k]["name"]) for k in t.get("required_order", []) if not self.is_optional(t, wire[k])]
        order += [ident(f["name"]) for f in t["fields"] if not self.is_optional(t, f) and ident(f["name"]) not in order]
        body.append(constructors(n, cdefs, order) + "\n")
        if t.get("string_shorthand"):
            f = next(x for x in t["fields"] if x["key"] == t["string_shorthand"])
            given = ident(f["name"])
            args = []
            for (ty, name, opt, field), (_, _, _, empty) in zip(comps, cdefs):
                if field is f:
                    args.append("value")
                elif empty is None:
                    raise SystemExit(f"{n}: the string shorthand {given} leaves the required member {name} unset")
                else:
                    args.append(empty)
            body.append(f"  /** The value naming only its `{f['key']}` (the schema's string shorthand): Rust resolves the rest. */\n"
                        f"  public static {n} from{pascal(f['name'])}({self.jty(f['type'])} value) {{\n    return new {n}({', '.join(args)});\n  }}\n\n")
        # encode: extra first so declared fields win over extra
        puts = [f"    Json.putAll(object, value.{getter('extra')}());\n"] if has_extra else []
        for ty, name, opt, f in comps:
            if f is None:
                continue
            call = f"value.{getter(name)}()"
            puts.append(f"    Json.put(object, {lit(f['key'])}, {call}, {self.enc(f['type'])});\n")
        body.append(f"  static JsonNode encode({n} value) {{\n    ObjectNode object = Json.object();\n{''.join(puts)}    return object;\n  }}\n\n")
        # decode
        reads = []
        for ty, name, opt, f in comps:
            if f is None:
                reads.append("Json.extra(object, KNOWN)")
            elif opt and f["type"]["k"] == "json":
                reads.append(f"Json.getJson(object, {lit(f['key'])})")
            else:
                reads.append(f"Json.get(object, {lit(f['key'])}, {self.dec(f['type'])})")
        sep = ",\n        "
        body.append(f"  static {n} decode(JsonNode node) {{\n    JsonNode object = Json.asObject(node);\n    return new {n}(\n        {sep.join(reads)});\n  }}\n")
        return HEAD + TYPE_IMPORTS + javadoc(t["doc"]) + f"@com.fasterxml.jackson.databind.annotation.JsonSerialize(converter = {n}.Encoding.class)\npublic final class {n}{implements} {{\n" + "".join(body) + f"  /** Writes this type as the JSON the SDK sends, wherever a Jackson mapper meets it (a handler's result, a host's own serialization). */\n  static final class Encoding extends com.fasterxml.jackson.databind.util.StdConverter<{n}, JsonNode> {{\n    @Override\n    public JsonNode convert({n} value) {{\n      return encode(value);\n    }}\n  }}\n\n}}\n"

    # ---- errors ----
    def errors_files(self) -> dict[str, str]:
        e = self.d["errors"]
        classes = e["classes"]
        files = {}
        rows = ",\n      ".join(f"Map.entry({lit(code)}, {pascal(cls)}Exception::new)" for code, cls in e["codes"].items())
        host_rows = ", ".join(f"Map.entry({lit(code)}, {lit(spec['message'])})" for code, spec in e["host"].items())
        files["IshException.java"] = (
            HEAD + TYPE_IMPORTS + "import com.fasterxml.jackson.databind.node.NullNode;\n\n" +
            javadoc("The one error of the SDK: Rust's message verbatim (the exception message), its stable code, its details (a JSON object, empty when Rust sent none) and, when a host callback failed, the host's own exception as the cause. One subclass per error type of the catalogue (error-codes.json).") +
            "public class IshException extends RuntimeException {\n"
            "  /** How the class of a code is built from an error answer. */\n  @FunctionalInterface\n  interface Maker {\n    IshException make(String message, String code, Map<String, JsonNode> details);\n  }\n\n"
            f"  private static final Map<String, Maker> MAKERS = Map.ofEntries(\n      {rows});\n\n"
            f"  private static final Map<String, String> HOST_ERRORS = Map.ofEntries({host_rows});\n\n"
            "  /** The text the error prints: Rust's message, as in every SDK. */\n  @Override\n  public String toString() {\n    return getMessage();\n  }\n\n"
            "  /** The catalogue error type name (e.g. {@code \"ApprovalRequired\"}, or {@code \"Ish\"} for the base class). */\n  public String type() {\n    String name = getClass().getSimpleName();\n    return name.endsWith(\"Exception\") ? name.substring(0, name.length() - \"Exception\".length()) : name;\n  }\n\n"
            "  /** The stable machine code Rust sent; empty when it sent none. */\n  public final Optional<String> code;\n"
            "  /** The details object Rust sent. */\n  public final Map<String, JsonNode> details;\n\n"
            "  /** An error with a message and no code. */\n  public IshException(String message) {\n    this(message, null, new LinkedHashMap<>(), null);\n  }\n\n"
            "  /** An error with a message and a code. */\n  public IshException(String message, String code) {\n    this(message, code, new LinkedHashMap<>(), null);\n  }\n\n"
            "  /** An error with a message, a code and details. */\n  public IshException(String message, String code, Map<String, JsonNode> details) {\n    this(message, code, details, null);\n  }\n\n"
            "  /** An error with a message, a code, details and the host error that caused it. */\n"
            "  public IshException(String message, String code, Map<String, JsonNode> details, Throwable cause) {\n    super(message);\n    Optional.ofNullable(cause).ifPresent(this::initCause);\n    this.code = Optional.ofNullable(code);\n    this.details = details == null ? new LinkedHashMap<>() : details;\n  }\n\n"
            "  /** The typed error of an error answer: the class of its code, Rust's message verbatim. */\n"
            "  static IshException fromEnvelope(JsonNode envelope) {\n"
            "    String message = envelope.path(\"error\").asText();\n"
            "    JsonNode sent = envelope.get(\"details\");\n"
            "    Map<String, JsonNode> details = sent == null || sent.isNull() ? new LinkedHashMap<>() : Json.readMap(Json::asJson).apply(sent);\n"
            "    return build(message, envelope.path(\"code\").asText(), details);\n  }\n\n"
            "  private static IshException build(String message, String answered, Map<String, JsonNode> details) {\n"
            "    Maker maker = MAKERS.get(answered);\n    return maker == null ? new IshException(message, answered, details) : maker.make(message, answered, details);\n  }\n\n"
            "  /** A host-raised error from the catalogue (`host_codes`), rendering its message template from `details`. */\n"
            "  static IshException hostError(String code, Map<String, JsonNode> details, Throwable cause) {\n"
            "    String message = HOST_ERRORS.get(code);\n"
            "    for (Map.Entry<String, JsonNode> entry : details.entrySet()) {\n"
            "      message = message.replace(\"{\" + entry.getKey() + \"}\", Json.textOfJson(entry.getValue()));\n"
            "    }\n"
            "    IshException error = build(message, code, details);\n"
            "    Optional.ofNullable(cause).ifPresent(error::initCause);\n"
            "    return error;\n"
            "  }\n\n"
            "  /** The failure report ish_ffi_callback_fail takes: the class name and message, and a typed ISH error's code and details. */\n"
            "  static JsonNode reportAsJson(Throwable error) {\n    ObjectNode report = Json.object();\n    report.put(\"type\", error.getClass().getSimpleName());\n"
            "    report.put(\"message\", Objects.toString(error.getMessage(), \"\"));\n"
            "    Optional.of(error).filter(IshException.class::isInstance).map(IshException.class::cast).ifPresent(typed -> {\n"
            "      report.put(\"code\", typed.code.orElse(null));\n      report.set(\"details\", Json.mapOf(Json::same).apply(typed.details));\n    });\n    return report;\n  }\n}\n")
        kinds = {"string": ("String", "Json::asString", "Json::str"), "integer": ("Long", "Json::asLong", "Json::integer"), "number": ("Double", "Json::asDouble", "Json::real"),
                 "boolean": ("Boolean", "Json::asBool", "Json::bool"), "object": ("Map<String, JsonNode>", "Json.readMap(Json::asJson)", "Json.mapOf(Json::same)"),
                 "array": ("List<JsonNode>", "Json.readList(Json::asJson)", "Json.listOf(Json::same)")}
        for cls, v in classes.items():
            n = f"{pascal(cls)}Exception"
            d = f"{pascal(cls)}Details"
            comps = []
            for member, spec in v["details"].items():
                ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                ts = [x for x in ts if x != "null"]
                ty, dec, enc = kinds[ts[0]] if len(ts) == 1 else ("JsonNode", "Json::asJson", "Json::same")
                if spec.get("x-ish-type"):
                    ty, dec, enc = spec["x-ish-type"], f"{spec['x-ish-type']}::decode", f"{spec['x-ish-type']}::encode"
                comps.append((ident(member), member, ty, dec, enc, spec.get("description", "")))
            need = [c for c in comps if c[1] in v["required"]]
            ctors = constructors(d, [(ty, name, f"The `{key}` detail.", None if key in v["required"] else "null") for name, key, ty, _, _, _ in comps], [name for name, key, *_ in sorted((c for c in comps if c[1] in v["required"]), key=lambda c: list(v["details"]).index(c[1]))]) if comps else ""
            puts = "".join(f"    Json.put(object, {lit(key)}, value.{getter(name)}(), {enc});\n" for name, key, _, _, enc, _ in comps)
            args = ",\n        ".join(f"Json.get(object, {lit(key)}, {dec})" for name, key, _, dec, _, _ in comps)
            decode = f"  static {d} decode(JsonNode node) {{\n    JsonNode object = Json.asObject(node);\n    return new {d}(\n        {args});\n  }}\n"
            if comps:
                files[f"{d}.java"] = (
                    HEAD + TYPE_IMPORTS + javadoc(f"The details members of a {cls} error: each is present when Rust sent it and it has its type.") + f"public final class {d} {{\n"
                    f"{ctors}\n"
                    f"  static JsonNode encode({d} value) {{\n    ObjectNode object = Json.object();\n{puts}    return object;\n  }}\n\n"
                    f"{decode}}}\n")
            files[f"{n}.java"] = (
                HEAD + TYPE_IMPORTS + javadoc(v["doc"]) + f"public final class {n} extends IshException {{\n"
                + (f"  /** A {cls} error (code {v['codes'][0]}). */\n  public {n}(String message) {{\n    super(message, {lit(v['codes'][0])});\n  }}\n\n")
                + (f"  /** A {cls} error (code {v['codes'][0]}) with its details. */\n  public {n}(String message, {d} details) {{\n    super(message, {lit(v['codes'][0])}, details == null ? new LinkedHashMap<>() : Json.readMap(Json::asJson).apply({d}.encode(details)));\n  }}\n\n" if comps else "")
                + f"  {n}(String message, String code, Map<String, JsonNode> details) {{\n    super(message, code, details);\n  }}\n"
                + (f"\n  /** The details of this error, typed as Rust decides (`ish_ffi_error_details`); empty when the error has none. */\n  public Optional<{d}> typedDetails() {{\n    return code.flatMap(given -> Json.readErrorDetails(given, details)).map({d}::decode);\n  }}\n" if comps else "")
                + "}\n")
        return files

    # ---- handlers ----
    def handler_files(self) -> dict[str, str]:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        files = {}
        for kind, h in kinds.items():
            files[f"{pascal(kind)}Handler.java"] = self.handler_java(kind, h)
        return files

    def hty(self, t: dict | None) -> str:
        if t is None:
            return "Void"
        return "ModelChunks" if t["k"] == "chunk_sink" else self.jty(t)

    def handler_java(self, kind: str, h: dict) -> str:
        n = pascal(kind) + "Handler"
        params = [(ident(p["name"]), self.hty(p["type"]), p["type"]) for p in h["params"]]
        ret = self.hty(h["returns"])
        sig = ", ".join([f"{t} {p}" for p, t, _ in params] + ["Cancellation cancel"])
        names = ", ".join([p for p, _, _ in params] + ["cancel"])
        if kind == "tool":
            decoded = ["name", "arguments"]
        elif kind == "model":
            decoded = [self.dec_call(params[0][2], "arguments"), "new ModelChunks(client.library(), id)"]
        elif kind == "storage_close":
            decoded = []
        else:
            t0 = params[0][2]
            decoded = ["arguments"] if t0["k"] == "json" else [self.dec_call(t0, "arguments")]
        decoded_args = ", ".join(decoded + ["cancel"])
        if h["returns"] is None:
            encode = "value -> NullNode.getInstance()"
        else:
            encode = self.enc(h["returns"])
        value = f"CompletableFuture.completedFuture(run.handle({names}))"
        wrap_blocking = (f"      run.handle({names});\n      return CompletableFuture.completedFuture(null);\n" if ret == "Void"
                         else f"      return {value};\n")
        return (HEAD + TYPE_IMPORTS + "import com.fasterxml.jackson.databind.node.NullNode;\nimport java.util.concurrent.CompletableFuture;\n\n" + javadoc(h["doc"]) +
                f"public final class {n} {{\n"
                f"  /** The handler as a blocking function: it runs to completion on the worker that serves the request. */\n  @FunctionalInterface\n  public interface Blocking {{\n    {'void' if ret == 'Void' else ret} handle({sig}) throws Exception;\n  }}\n\n"
                f"  /** The handler as an asynchronous function: it answers with a future (usable with the async forms of the calls). */\n  @FunctionalInterface\n  public interface Async {{\n    CompletableFuture<{ret}> handleAsync({sig}) throws Exception;\n  }}\n\n"
                f"  private final Async run;\n  private final boolean asynchronous;\n\n  private {n}(Async run, boolean asynchronous) {{\n    this.run = run;\n    this.asynchronous = asynchronous;\n  }}\n\n"
                f"  /** A handler that runs to completion on the calling worker. */\n  public static {n} blocking(Blocking run) {{\n    return new {n}(({', '.join(p for p, _, _ in params + [('cancel', '', None)])}) -> {{\n{wrap_blocking}    }}, false);\n  }}\n\n"
                f"  /** An asynchronous handler (usable with the async forms of the calls). */\n  public static {n} asynchronous(Async run) {{\n    return new {n}(run, true);\n  }}\n\n"
                f"  /** The route that serves this handler's requests. */\n  Session.Route route(%%CLIENT%% client) {{\n    return (name, arguments, cancel, id) -> Session.work(cancel, () -> run.handleAsync({decoded_args}).thenApply({encode}), asynchronous);\n  }}\n"
                + (self.tool_tables() if kind == "tool" else "") + "}\n")

    def tool_tables(self) -> str:
        return ("\n  /** A route serving every callback name from a table of handlers (a name not in the table is not registered). */\n"
                "  static Session.Route table(%%CLIENT%% client, Map<String, ToolHandler> handlers) {\n"
                "    return (name, arguments, cancel, id) -> Optional.ofNullable(handlers.get(name)).orElseThrow(() -> client.require(\"handler\", \"not_registered\", name)).route(client).serve(name, arguments, cancel, id);\n  }\n\n"
                "  /** A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments. */\n"
                "  static Session.Route selected(%%CLIENT%% client, Map<String, ToolHandler> handlers, String field, String subject) {\n"
                "    return (name, arguments, cancel, id) -> {\n      String key = Json.field(arguments, field).filter(JsonNode::isTextual).map(JsonNode::textValue).orElse(null);\n"
                "      return Optional.ofNullable(key).map(handlers::get).orElseThrow(() -> client.require(subject, \"not_registered\", key)).route(client).serve(key, arguments, cancel, id);\n    };\n  }\n")

    # ---- the files ----
    def runtime_files(self) -> dict[str, str]:
        files = {}
        for name in RUNTIME_FILES:
            text = (HERE / "java" / f"{name}.java").read_text(encoding="utf-8")
            if name == "Session":
                text = text.replace("%%BLOCKING_CALL_MASK%%", f"0x{self.d['runtime']['session']['blocking_call_mask']:X}")
            files[f"{name}.java"] = BANNER + (_library_lookup(text) if name == "Kernel" else text)
        return files

    def render(self) -> dict[str, str]:
        files = {}
        files.update(self.type_files())
        files.update(self.errors_files())
        files.update(self.handler_files())
        files.update(self.runtime_files())
        files["Native.java"] = native_java(self.d, self.header)
        files.update(self.class_files())
        return {f"src/main/java/{PKG.replace('.', '/')}/{k}": v for k, v in files.items()}


def _render_files(description: dict, header_text: str) -> dict[str, str]:
    return Emitter(description, header_text).render()


def render_files(description: dict, header_text: str) -> dict[str, str]:
    result = _render_files(description, header_text)
    return resolve(description, result)


def _dispatch_java(description: dict) -> str:
    """Conformance support: the typed client method of an operation, called from an operation name and a JSON payload,
    and the typed value of any SDK type from JSON and back.

    The class sits in the SDK's package (compiled with the runner) so the request and response codecs stay package-private."""
    arms, regs = [], []
    for m in description["client_methods"]:
        rq, rs = m["request"], m["response"]
        request = f"{rq}.decode(payload)" if rq else "payload"
        answer = f"{rs}.encode(client.{ident(m['name'])}({request}))" if rs else f"client.{ident(m['name'])}({request})"
        arms.append(f"      case {lit(m['op'])} -> {answer};\n")
    names = sorted(description["types"])

    def codec(name: str) -> str:
        if description["types"][name]["kind"] == "union":
            return f"Unions::decode{name}, Unions::encode{name}"
        return f"{name}::decode, {name}::encode"

    for start in range(0, len(names), 200):
        body = "".join(f"    reg({n}.class, {codec(n)});\n" for n in names[start:start + 200])
        regs.append(f"  private static void part{start // 200}() {{\n{body}  }}\n\n")
    calls = "".join(f"    part{i}();\n" for i in range(len(regs)))
    return (BANNER + f"package {PKG};\n\nimport com.fasterxml.jackson.databind.JsonNode;\nimport java.util.HashMap;\nimport java.util.Map;\nimport java.util.Optional;\nimport java.util.function.Function;\n\n"
            "/** Typed dispatch of the conformance runner: an operation name and a JSON payload become one call of the SDK's typed client method and its typed response again as JSON. Every request and response passes through the SDK's types. */\n"
            "public final class Dispatch {\n  private Dispatch() {}\n\n"
            "  private static final Map<Class<?>, Function<JsonNode, Object>> DECODERS = new HashMap<>();\n"
            "  private static final Map<Class<?>, Function<Object, JsonNode>> ENCODERS = new HashMap<>();\n\n"
            "  @SuppressWarnings(\"unchecked\")\n  private static <T> void reg(Class<T> type, Function<JsonNode, T> decoder, Function<T, JsonNode> encoder) {\n    DECODERS.put(type, decoder::apply);\n    ENCODERS.put(type, value -> encoder.apply((T) value));\n  }\n\n"
            + "".join(regs) + "  static {\n" + calls + "  }\n\n"
            "  /** The SDK type `type` decoded from JSON (an invalid value fails with the SDK's invalid_argument error). */\n"
            "  public static <T> T typed(Class<T> type, JsonNode value) {\n    return type.cast(DECODERS.get(type).apply(value));\n  }\n\n"
            "  /** An SDK value as JSON. */\n  public static JsonNode toJson(Object value) {\n    return ENCODERS.get(value.getClass()).apply(value);\n  }\n\n"
            "  public static Optional<JsonNode> call(%%CLIENT%% client, String operation, JsonNode payload) {\n    return Optional.ofNullable(switch (operation) {\n"
            + "".join(arms) + "      default -> null;\n    });\n  }\n}\n")


def dispatch_java(description: dict) -> str:
    result = _dispatch_java(description)
    return resolve_text(description, result)
