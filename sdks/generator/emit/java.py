"""Java emitter: the Java SDK, generated from the one SDK description (sdks/generator/describe/api.json) and ish.h.

Emits four packages under io.github.ishharness (sdks/java):

  io.github.ishharness            the public API: Agent, Tool, the classes (Context, Sandbox, ...), AgentStream, Cancellation and the
                                  few data types the description lists as top level (AgentRunResponse, StreamEvent, ModelConfig, ProviderKind);
  io.github.ishharness.types      every other request, response and data type (value classes with `withX` setters, open enums, unions);
  io.github.ishharness.errors     the one exception hierarchy (IshError and one subclass per error type, each with typed `getDetails()`);
  io.github.ishharness.internal   the plumbing the other three share and Java cannot keep package-private across packages: the JSON codecs,
                                  the library loader and the FFM binding. Not API: nothing in it is meant to be called by a host.

There is no client: the native library is loaded on first use. No line of the SDK is hand-written. Python stdlib only.
"""

from __future__ import annotations

import json
import re

import sys
from pathlib import Path

from java_classes import ClassesMixin
from java_native import native_java
from java_util import ALL_IMPORTS, BANNER, PKG, const_name, head, constructors, getter, ident, javadoc, lit, method_ident, pascal, setter

sys.path.append(str(Path(__file__).resolve().parents[1]))
from targets import native_library  # noqa: E402

HERE = Path(__file__).resolve().parent

_PIN_METHOD = re.compile(r"^  (?:public |private |protected )?(?:static )?(?:final )?(?:<[^>]+> )?(?:[\w.<>\[\], ?]+ )?(?P<name>\w+)\((?P<args>.*)\)(?: throws [\w., ]+)? \{$")
_PIN_TRIGGERS = ("Ish.call", "Calls.", "Ish.library", "Wire.handle")


_PIN_SKIP = {"String", "int", "long", "boolean", "double", "float", "short", "byte", "char", "Integer", "Long", "Boolean", "Double", "Float"}


def _pin_params(args: str) -> list[str]:
    """The names of the parameters of a method that are objects (a handle object, an options value, a list of them): what the call keeps reachable besides its receiver."""
    depth, current, parts = 0, "", []
    for ch in args:
        depth += ch in "<(["
        depth -= ch in ">)]"
        if ch == "," and depth == 0:
            parts.append(current)
            current = ""
        else:
            current += ch
    parts.append(current)
    names = []
    for part in parts:
        words = part.replace("final ", "").split()
        if len(words) >= 2 and re.fullmatch(r"\w+", words[-1]) and words[0] not in _PIN_SKIP:
            names.append(words[-1])
    return names


def pinned(text: str) -> str:
    """Keeps the receiver and the object parameters of every method of the emitted classes that calls into Rust reachable until it returns: they are held by a local
    and fenced in a finally block (the runtime may treat an object as dead after its last use, which would let the cleaner release a handle Rust is using).
    That is the whole of it: an object a call returns remembers nothing, what Rust still uses after the call it keeps itself."""
    lines = text.split("\n")
    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        m = _PIN_METHOD.match(line)
        if m and not line.startswith("   ") and not re.search(r"\b(class|interface|record|enum|new|return|else|if|for|while|switch|try|catch)\b", line.split("(")[0]):
            end = next((j for j in range(i + 1, len(lines)) if lines[j] == "  }"), None)
            body = lines[i + 1:end] if end is not None else []
            if end is not None and any(t in "\n".join(body) for t in _PIN_TRIGGERS):
                static = re.match(r"^  (?:public |private |protected )?static ", line) is not None
                held = ([] if static else ["this"]) + _pin_params(m.group("args"))
                out.append(line)
                out.append(f"    Object[] pins_ = {{{', '.join(held)}}};")
                out.append("    try {")
                for b in body:
                    out.append(("  " + b) if b else b)
                out.append("    } finally {")
                out.append("      java.lang.ref.Reference.reachabilityFence(pins_);")
                out.append("    }")
                out.append("  }")
                i = end + 1
                continue
        out.append(line)
        i += 1
    return "\n".join(out)
# The runtime files and the package each is emitted into ("" is the root package, whose classes stay package-private).
RUNTIME_FILES = {"Cancellation": "", "Session": "", "Calls": "", "HandleCell": "", "PullQueue": "", "StreamLoop": "", "ModelChunks": "", "Ish": "", "Wire": "internal", "Kernel": "internal", "Handled": "internal"}

def _library_lookup(text: str) -> str:
    """Kernel.java with the one native-library lookup (targets/native_library.py) filled in."""
    quoted = lambda mapping: ", ".join(f'"{k}", "{v}"' for k, v in mapping.items())
    bundled = {f"{s}-{a}": native_library.bundled_relative(s, a) for s, a in native_library.PLATFORMS}
    tables = (f"  private static final Map<String, String> FILES = Map.of({quoted(native_library.FILES)});\n"
              f"  private static final Map<String, String> BUNDLED = Map.of(\n      {quoted(bundled)});\n"
              f"  private static final Map<String, String> ARCHITECTURES = Map.of({quoted(native_library.ARCHITECTURES)});\n"
              f"  /** The characters trimmed from both ends of ISH_NATIVE_LIBRARY, and the only ones: the six ASCII white-space characters ({{@code strip()}} would\n"
              f"   * also remove U+001C to U+001F, which the other SDKs keep). */\n"
              f"  private static final String TRIMMED = {json.dumps(native_library.TRIM)};\n"
              f"  /** The folder below the base that is the loader's alone. */\n"
              f"  private static final String EXTRACTION_FOLDER = {json.dumps(native_library.EXTRACTION_FOLDER)};")
    return text.replace("%%WINDOWS_SEARCH%%", f"{native_library.WINDOWS_SEARCH:#x}").replace("%%LOOKUP%%", native_library.comment("").replace("\n", "\n * ").strip().replace(f"{native_library.BUNDLED_DIRECTORY}/<os>-<arch>/<file>", f"{{@code {native_library.BUNDLED_DIRECTORY}/<os>-<arch>/<file>}}")).replace("%%TABLES%%", tables).replace("%%SYSTEM_ACCOUNTS%%", ", ".join(json.dumps(sid) for sid in native_library.WINDOWS_SYSTEM_ACCOUNTS)).replace("%%ENCLOSING_ACCOUNTS%%", ", ".join(json.dumps(sid) for sid in native_library.WINDOWS_ENCLOSING_ACCOUNTS)).replace("%%OWNER_RIGHTS%%", json.dumps(native_library.WINDOWS_OWNER_RIGHTS)).replace("%%SWAP_RIGHTS%%", f"{native_library.WINDOWS_SWAP_RIGHTS:#x}")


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
        ns = d["namespaces"]
        self.top = set(ns["top"])
        self.in_types = set(ns["types"])
        self.classes = d["classes"]
        # host options a method takes (the cancellation, a function) that its request type does not carry: the request type gets them as members that are never sent
        self.host_extra: dict[str, dict[str, dict]] = {}
        for c in self.classes.values():
            for m in c.get("methods", []):
                if m.get("request"):
                    for h in m["options"]["host"]:
                        self.host_extra.setdefault(m["request"], {})[h["name"]] = h

    # ---- where a name lives ----
    def package_of(self, name: str) -> str:
        """The package of a type or class: "" (root, the public top level), "types", or "internal" (a type only the plumbing names)."""
        if name in self.top:
            return ""
        if name in self.in_types and self.T.get(name, {}).get("public", True):
            return "types"
        return "internal"

    # ---- type mapping ----
    def jty(self, t: dict) -> str:
        k = t["k"]
        if k in ("string", "integer", "number", "boolean"):
            return {"string": "String", "integer": "Long", "number": "Double", "boolean": "Boolean"}[k]
        if k == "json":
            return "Object"
        if k == "json_object":
            return "ObjectNode"
        if k == "bytes":
            return "byte[]"
        if k == "list":
            return f"List<{self.jty(t['of'])}>"
        if k == "map":
            return f"Map<String, {self.jty(t['of'])}>"
        if k in ("type", "class"):
            return t["name"]
        raise SystemExit(f"type {t}")

    def member_ty(self, f: dict) -> str:
        """The public Java type of a member: the class (or list of classes) of a handle member, else its wire type."""
        h = f.get("handle")
        if h:
            return f"List<{h['class']}>" if h["list"] else h["class"]
        if f.get("host"):
            return self.host_ty(f["host"], f["name"])
        return self.jty(f["type"])

    def enc(self, t: dict) -> str:
        """Java expression of the Function<T, JsonNode> that encodes a value of type t."""
        k = t["k"]
        simple = {"string": "Wire::str", "integer": "Wire::integer", "number": "Wire::real", "boolean": "Wire::bool", "json": "Wire::fromPlain",
                  "json_object": "Wire::same", "bytes": "Wire::bytes"}
        if k in simple:
            return simple[k]
        if k == "list":
            return f"Wire.listOf({self.enc(t['of'])})"
        if k == "map":
            return f"Wire.mapOf({self.enc(t['of'])})"
        if k == "class":
            return "Handled::wire"
        n = t["name"]
        return f"Unions::encode{n}" if n in self.unions else f"{n}Codec::encode"

    def member_enc(self, f: dict) -> str:
        h = f.get("handle")
        if h:
            return "Wire.listOf(Handled::wire)" if h["list"] else "Handled::wire"
        if f.get("empty_unset"):
            return "Wire::plain"  # a plain text member: the empty string is not set and never sent (runtime.json json_codec)
        return self.enc(f["type"])

    def ref(self, t: dict) -> str:
        """The catalogue reference of type t, which Rust judges an answer against (a handle is its id)."""
        if t["k"] == "class":
            return '{"k":"string"}'
        if t["k"] in ("list", "map"):
            return f'{{"k":"{t["k"]}","of":{self.ref(t["of"])}}}'
        return json.dumps({key: t[key] for key in ("k", "name") if key in t}, separators=(",", ":"))

    def pure(self, t: dict) -> str:
        """Java expression of the Function<JsonNode, T> that reads a judged value of type t."""
        k = t["k"]
        simple = {"string": "JsonNode::textValue", "integer": "Wire::exact", "number": "JsonNode::doubleValue", "boolean": "JsonNode::booleanValue",
                  "json": "Wire::toPlain", "json_object": "ObjectNode.class::cast", "bytes": "Wire::base64"}
        if k in simple:
            return simple[k]
        if k in ("list", "map"):
            return f"Wire.read{'List' if k == 'list' else 'Map'}({self.pure(t['of'])})"
        n = t["name"]
        return f"Unions::read{n}" if n in self.unions else f"{n}Codec::read"

    def dec(self, t: dict) -> str:
        """Java expression of the Function<JsonNode, T> that judges an answer of type t and reads it."""
        if t["k"] == "type":
            n = t["name"]
            return f"Unions::decode{n}" if n in self.unions else f"{n}Codec::decode"
        return f"Wire.judged({lit(self.ref(t))}, {self.pure(t)})"

    def dec_call(self, t: dict, arg: str) -> str:
        """Java expression decoding the JSON node `arg` as type t."""
        if t["k"] == "type":
            n = t["name"]
            return f"Unions.decode{n}({arg})" if n in self.unions else f"{n}Codec.decode({arg})"
        return f"{self.dec(t)}.apply({arg})"

    def encode_call(self, t: dict, arg: str) -> str:
        if t["k"] == "type":
            n = t["name"]
            return f"Unions.encode{n}({arg})" if n in self.unions else f"{n}Codec.encode({arg})"
        return f"{self.enc(t)}.apply({arg})"

    # ---- types ----
    def type_files(self) -> dict[str, str]:
        out = {}
        for name, t in self.T.items():
            pkg = self.package_of(name)
            prefix = f"{pkg}/" if pkg else ""
            if t["kind"] == "enum":
                out[f"{prefix}{name}.java"] = self.enum_java(t, pkg)
                out[f"internal/{name}Codec.java"] = self.enum_codec(t)
            elif t["kind"] == "struct":
                out[f"{prefix}{name}.java"] = self.struct_java(t, pkg)
                out[f"internal/{name}Codec.java"] = self.struct_codec(t)
            else:
                out[f"{prefix}{name}.java"] = head(pkg) + javadoc(t["doc"]) + f"public sealed interface {name} permits {', '.join(t['variants'])} {{}}\n"
        out["internal/Unions.java"] = self.unions_java()
        return out

    def enum_java(self, t: dict, pkg: str) -> str:
        n = t["name"]
        consts, seen = [], set()
        for v in t["values"]:
            c = const_name(v["name"])
            while c in seen:
                c += "_"
            seen.add(c)
            consts.append(f"  public static final {n} {c} = new {n}({lit(v['value'])});\n")
        return (head(pkg) + "import com.fasterxml.jackson.databind.annotation.JsonSerialize;\nimport io.github.ishharness.internal.*;\n\n"
                + javadoc(t["doc"] or f"The {n} value type: any string is accepted and Rust validates it.")
                + f"@JsonSerialize(using = {n}Codec.Encoding.class)\npublic record {n}(String value) {{\n{''.join(consts)}\n"
                f"  /** An enum value: any text is accepted; Rust validates it. */\n  public {n}(String value) {{\n    this.value = value;\n  }}\n\n"
                f"  /** The value of an enum's text (null stays null): any text is accepted; Rust validates it. */\n  public static {n} of(String text) {{\n    return text == null ? null : new {n}(text);\n  }}\n}}\n")

    def codec_head(self, n: str, extra: str = "") -> str:
        return (head("internal") + ALL_IMPORTS + "import com.fasterxml.jackson.core.JsonGenerator;\nimport com.fasterxml.jackson.databind.JsonSerializer;\nimport com.fasterxml.jackson.databind.SerializerProvider;\n\n" + extra
                + f"/** The JSON codec of {n}. */\npublic final class {n}Codec {{\n  private {n}Codec() {{}}\n\n")

    def judging(self, n: str) -> str:
        return (f"  public static {n} decode(JsonNode node) {{\n"
                f"    return Wire.judged({lit(self.ref({'k': 'type', 'name': n}))}, {n}Codec::read).apply(node);\n  }}\n\n")

    def encoding_class(self, n: str, filled: bool = False) -> str:
        """Writes a value wherever a Jackson mapper meets it; the members the SDK fills itself are never shown."""
        written = "Wire.unfilled(encode(value))" if filled else "encode(value)"
        return (f"  /** Writes a {n} as JSON (a function's result, a host's own serialization). */\n"
                f"  public static final class Encoding extends JsonSerializer<{n}> {{\n    @Override\n"
                f"    public void serialize({n} value, JsonGenerator generator, SerializerProvider provider) throws java.io.IOException {{\n"
                f"      generator.writeTree(Wire.shown({written}, provider));\n    }}\n  }}\n}}\n")

    def enum_codec(self, t: dict) -> str:
        n = t["name"]
        return (self.codec_head(n) + f"  public static JsonNode encode({n} value) {{\n    return Wire.str(value.value());\n  }}\n\n"
                + self.judging(n) + f"  public static {n} read(JsonNode node) {{\n    return new {n}(node.textValue());\n  }}\n\n" + self.encoding_class(n))

    def unions_java(self) -> str:
        parts = [head("internal") + ALL_IMPORTS + "import java.util.function.Function;\n\n/** The codecs of the union types: encoding by the variant, decoding by asking Rust (`ish_ffi_union_variant`). */\npublic final class Unions {\n  private Unions() {}\n\n"]
        for n, t in self.unions.items():
            rows = ",\n      ".join(f"{v}.class, value -> {v}Codec.encode(({v}) value)" for v in t["variants"])
            table = ",\n      ".join(f"{lit(v)}, {v}Codec::read" for v in t["variants"])
            parts.append(f"  private static final Map<Class<?>, Function<Object, JsonNode>> {n.upper()}_ENCODERS = Map.of(\n      {rows});\n\n"
                         f"  private static final Map<String, Function<JsonNode, {n}>> {n.upper()}_DECODERS = Map.of(\n      {table});\n\n"
                         f"  public static JsonNode encode{n}({n} value) {{\n    return {n.upper()}_ENCODERS.get(value.getClass()).apply(value);\n  }}\n\n"
                         f"  public static {n} decode{n}(JsonNode node) {{\n    return Wire.judged({lit(self.ref({'k': 'type', 'name': n}))}, Unions::read{n}).apply(node);\n  }}\n\n"
                         f"  public static {n} read{n}(JsonNode node) {{\n    return Wire.readVariant({n.upper()}_DECODERS, node);\n  }}\n\n")
        return "".join(parts).rstrip() + "\n}\n"

    def struct_members(self, t: dict) -> list[tuple[dict | None, str, str]]:
        """(field or None for `extra`, java type, java name) of every member of a struct, in order."""
        fields = [f for f in t["fields"] if f.get("render") != "filled"]
        have = {f["name"] for f in fields}
        for name, h in self.host_extra.get(t["name"], {}).items():
            if name not in have:
                fields.append({"key": name, "name": name, "type": {"k": "json"}, "required": False, "nullable": False, "doc": f"Host option `{name}`: used by this SDK, never sent.", "host": h})
        out = [(f, self.member_ty(f), ident(f["name"])) for f in fields]
        if t.get("extra") == "send" and not t.get("union_member"):
            out.append((None, "Map<String, JsonNode>", "extra"))
        return out

    def struct_java(self, t: dict, pkg: str) -> str:
        n = t["name"]
        members = self.struct_members(t)
        cdefs = [(ty, name, f["doc"] if f else "Members this SDK version does not know, kept as given.", "null") for f, ty, name in members]
        implements = f" implements {', '.join(self.variant_of[n])}" if n in self.variant_of else ""
        nn = frozenset(name for f, ty, name in members if f and f.get('render') == 'required')
        body = [constructors(n, cdefs, enums=frozenset(k for k, v in self.T.items() if v['kind'] == 'enum'), nonnull=nn, aside=True, secret=frozenset(name for f, _, name in members if (f.get("secret") if f else t.get("secret_extra")))) + "\n"]
        if t.get("string_shorthand"):
            f = next(x for x in t["fields"] if x["key"] == t["string_shorthand"])
            body.append(f"  /** The value naming only its `{f['key']}` (the schema's string shorthand): Rust resolves the rest. */\n"
                        f"  public static {n} from{pascal(f['name'])}({self.member_ty(f)} value) {{\n    return new {n}().{setter(ident(f['name']))}(value);\n  }}\n")
        return (head(pkg) + ALL_IMPORTS + "import com.fasterxml.jackson.databind.annotation.JsonSerialize;\n\n" + javadoc(t["doc"])
                + f"@JsonSerialize(using = {n}Codec.Encoding.class)\npublic final class {n}{implements} {{\n" + "".join(body) + "}\n")

    def struct_codec(self, t: dict) -> str:
        n = t["name"]
        members = self.struct_members(t)
        has_extra = bool(members) and members[-1][0] is None
        keeps = t.get("extra") == "keep" and not t.get("union_member")  # Rust's unknown members: kept beside the value, never a member of it
        # a plain text member left empty is not sent, nor an empty `extra` (Rust folds it into the request itself): Rust decides
        plain = [lit(f["key"]) for f, _, _ in members if f is not None and f.get("empty_unset") and not f.get("handle") and not f.get("host")]
        plain += ['"extra"'] if has_extra else []
        puts = [f"    Wire.put(object, \"extra\", value.{getter('extra')}(), Wire.mapOf(Wire::same));\n"] if has_extra else []
        reads = [f"    Wire.keepExtra(value, object);\n"] if keeps or has_extra else []
        filled = [f["key"] for f in t["fields"] if f.get("render") == "filled" and f.get("key")]
        for key in filled:
            reads.append(f"    Wire.keep(value, {lit(key)}, object.get({lit(key)}));\n")
        for f, ty, name in members:
            if f is None:
                reads.append(f"    value.{setter(name)}(Wire.get(object, \"extra\", Wire.readMap(Wire::same)));\n")
                continue
            if f.get("host"):
                continue
            enc = "Wire::str" if f.get("empty_unset") and not f.get("handle") else self.member_enc(f)
            puts.append(f"    Wire.{'putSent' if f.get('null_sent') else 'put'}(object, {lit(f['key'])}, value.{getter(name)}(), {enc});\n")
            if f.get("handle"):
                h = f["handle"]
                one = f"Wire.borrow({h['class']}.class)"
                reads.append(f"    value.{setter(name)}(Wire.get(object, {lit(f['key'])}, {'Wire.readList(' + one + ')' if h['list'] else one}));\n")
                continue
            reads.append(f"    value.{setter(name)}(Wire.get(object, {lit(f['key'])}, {self.pure(f['type'])}));\n")
        record = ", ".join(["value", "object", *plain])
        return (self.codec_head(n) + "\n"
                + f"  public static JsonNode encode({n} value) {{\n    ObjectNode object = Wire.object();\n{''.join(puts)}    Wire.record({record});\n    return object;\n  }}\n\n"
                + self.judging(n) + f"  public static {n} read(JsonNode object) {{\n    {n} value = new {n}();\n{''.join(reads)}    Wire.recordNulls(value, object);\n    return value;\n  }}\n\n"
                + self.encoding_class(n, filled))

    # ---- errors ----
    def errors_files(self) -> dict[str, str]:
        e = self.d["errors"]
        classes = e["classes"]
        files = {}
        rows = ",\n      ".join(f"Map.entry({lit(cls)}, Wire.maker({pascal(cls)}Error.class))" for cls in classes)
        preload = ", ".join(f"Map.entry({lit(code)}, {lit(e['codes'][code])})" for code in native_library.PRELOAD_CODES)
        files["NonNull.java"] = (
            head() + "import java.lang.annotation.*;\n\n" + javadoc("Marks a getter whose member Rust always sends (the schema requires it and it is not nullable); every other getter may return null.")
            + "@Documented\n@Retention(RetentionPolicy.RUNTIME)\n@Target(ElementType.METHOD)\npublic @interface NonNull {\n}\n")
        files["internal/Errors.java"] = (
            head("internal") + ALL_IMPORTS + javadoc("Builds the typed errors: the class of an error answer's code (Rust's message verbatim) and the host-raised errors of the catalogue (`host_codes`).")
            + "public final class Errors {\n"
            "  /** How the class of a code is built from an error answer. */\n  @FunctionalInterface\n  interface Maker {\n    IshError make(String message, String code, Map<String, JsonNode> details);\n  }\n\n"
            f"  private static final Map<String, Maker> MAKERS = Map.ofEntries(\n      Map.entry(\"Ish\", (message, code, details) -> new IshError(message, Optional.ofNullable(code), details)),\n      {rows});\n\n"
            f"  private static final Map<String, String> PRELOAD = Map.ofEntries({preload});\n" "  private Errors() {}\n\n"
            "  /** The typed error of an error answer: its code's class as `library`, which answered, names it (none, null: a code the SDK words). */\n"
            "  public static IshError fromEnvelope(JsonNode envelope, Native library) {\n"
            "    String message = envelope.path(\"error\").asText();\n" "    Map<String, JsonNode> details = Wire.readMap(Wire::same).apply(envelope.get(\"details\"));\n"
            "    IshError error = build(message, envelope.path(\"code\").asText(), details, library);\n"
            "    Optional.ofNullable(envelope.get(\"cause\")).ifPresent(cause -> error.initCause(new RuntimeException(cause.asText())));\n    return error;\n  }\n\n"
            "  static IshError build(String message, String answered, Map<String, JsonNode> details, Native library) {\n" "    if (library == null) return MAKERS.get(PRELOAD.get(answered)).make(message, answered, details);\n    JsonNode asked = Wire.parseEnvelope(library.normalize(library.unionVariant(\"ErrorType\", Wire.str(answered).toString())));\n"
            "    // a failed answer is not classed (asking for its class would ask again): the error is raised as it is\n    return asked.path(\"ok\").booleanValue() ? MAKERS.get(asked.path(\"data\").path(\"type\").asText()).make(message, answered, details) : new IshError(message, Optional.ofNullable(answered), details);\n  }\n\n"
            "  /**\n   * The failure report ish_ffi_callback_fail takes, of what this SDK holds: the error's message (null when it has none or cannot be\n"
            "   * read), its class name (`fallback`), and a typed ISH error's code and details. Details that cannot be written are left out, which\n"
            "   * Rust is told: the request is always answered. Rust names an error without a message and reads the details.\n   */\n"
            "  public static JsonNode report(Throwable error) {\n    ObjectNode report = Wire.object();\n"
            "    report.put(\"fallback\", error.getClass().getSimpleName());\n"
            "    try {\n      report.put(\"message\", error.getMessage());\n    } catch (RuntimeException unreadable) {\n      report.remove(\"message\");\n    }\n"
            "    Optional<IshError> typed = Optional.of(error).filter(IshError.class::isInstance).map(IshError.class::cast);\n"
            "    typed.ifPresent(ish -> report.put(\"code\", ish.getCode()));\n"
            "    try {\n      typed.ifPresent(ish -> report.set(\"details\", Wire.mapOf(Wire::same).apply(ish.getRawDetails())));\n      return answered(report);\n"
            "    } catch (RuntimeException unwritable) {\n      report.remove(\"details\");\n      report.put(\"details_unwritable\", true);\n      return answered(report);\n    }\n  }\n\n"
            "  /** An error nobody waits for (a release, a notice) is Rust's to report. */\n"
            "  public static void unheard(Throwable error) {\n    try {\n      Kernel.load();\n    } catch (RuntimeException unloaded) {\n      return; // not loaded: every call that needs the library raises the load failure\n    }\n    Kernel.load().unionVariant(\"HostUnheard\", Wire.text(report(error)));\n  }\n\n"
            "  /** Runs what nobody waits for: what it throws is reported, where the cleaner would hide it. */\n"
            "  public static void unheard(Runnable action) {\n    try {\n      action.run();\n    } catch (Throwable error) {\n      unheard(error);\n    }\n  }\n\n"
            "  private static JsonNode answered(ObjectNode report) {\n"
            "    return Wire.readEnvelope(Kernel.load().unionVariant(\"HostFailureReport\", Wire.text(report))).path(\"report\");\n  }\n}\n")
        loader = native_library.PRELOAD_CODES  # the only codes the SDK words itself: the lookup's (no library is loaded yet, or the C-string boundary) and the two a library cannot word about itself
        rows = "".join(f"      {{{lit(code)}, {lit(e['host'][code]['message'])}}},\n" for code in loader)
        files["internal/HostErrors.java"] = (
            head("internal") + ALL_IMPORTS + javadoc("The one way the SDK raises a failure of its own: Rust words it (`ish_ffi_host_error`), except that while no library is loaded the lookup's codes are worded here from the catalogue's message.")
            + "public final class HostErrors {\n"
            f"  private static final String[][] LOADER = {{\n{rows}  }};\n\n"
            "  private HostErrors() {}\n\n"
            "  /** The error of a catalogue kind, worded by Rust from `details`. */\n"
            "  public static IshError raise(String kind, Map<String, JsonNode> details, Throwable cause) {\n"
            "    Optional<String[]> local = Arrays.stream(LOADER).filter(row -> row[0].equals(kind)).findFirst();\n"
            "    if (local.isPresent() && !Kernel.isLoaded()) {\n      return withCause(Errors.build(filled(local.get()[1], details), kind, details, null), cause);\n    }\n"
            "    Native library = Kernel.load();\n"
            "    // Rust normalises its own answer; normalising it again would word a failure of that with this very call.\n"
            "    String answer = library.hostError(kind, Wire.text(Wire.mapOf(Wire::same).apply(details)));\n"
            "    return withCause(Errors.fromEnvelope(Wire.parse(answer), library), cause);\n"
            "  }\n\n"
            "  /** Raises Rust's error for a completion status that refuses the chunk or the start of a call. */\n"
            "  public static void checkStatus(String kind, int status) {\n"
            "    Wire.field(Wire.readEnvelope(Kernel.load().unionVariant(\"HostStatus:\" + kind, Integer.toString(status))), \"failure\").ifPresent(failure -> {\n"
            "      throw Errors.fromEnvelope(failure, Kernel.load());\n    });\n  }\n\n"
            "  private static String filled(String template, Map<String, JsonNode> details) {\n"
            "    String message = template;\n"
            "    for (Map.Entry<String, JsonNode> entry : details.entrySet()) {\n"
            "      message = message.replace(\"{\" + entry.getKey() + \"}\", entry.getValue().asText()); // no library is asked: none may load\n"
            "    }\n    return message;\n  }\n\n"
            "  private static IshError withCause(IshError error, Throwable cause) {\n"
            "    Optional.ofNullable(cause).ifPresent(error::initCause);\n    return error;\n  }\n}\n")
        files["errors/IshError.java"] = (
            head("errors") + ALL_IMPORTS
            + javadoc("The one error of the SDK: Rust's message verbatim (the exception message), its stable code, its raw details and, when a host function failed, the host's own exception as the cause. One subclass per error type of the catalogue (error-codes.json), each with its typed `getDetails()`.")
            + "public class IshError extends RuntimeException {\n"
            "  private final String code;\n  private final Map<String, JsonNode> details;\n  private final String catalogueType;\n\n"
            "  /** The text the error prints: Rust's message, as in every SDK. */\n  @Override\n  public String toString() {\n    return getMessage();\n  }\n\n"
            "  /** The catalogue error type name. */\n  public String type() {\n    return catalogueType;\n  }\n\n"
            "  /** The stable machine code Rust sent; null when it sent none. */\n  public String getCode() {\n    return code;\n  }\n\n"
            "  /** The details object Rust sent, as JSON members (empty when it sent none). */\n  public Map<String, JsonNode> getRawDetails() {\n    return details;\n  }\n\n"
            "  /** An error with a message, a code (empty for an error that does not come from Rust) and details. */\n  public IshError(String message, Optional<String> code, Map<String, JsonNode> details) {\n    this(message, code, details, null);\n  }\n\n"
            "  /** An error with a message, a code, details and the host error that caused it. */\n"
            "  public IshError(String message, Optional<String> code, Map<String, JsonNode> details, Throwable cause) {\n    this(message, code, details, cause, \"Ish\");\n  }\n\n  IshError(String message, String code, String type) { this(message, code, new LinkedHashMap<>(), type); }\n  IshError(String message, String code, Map<String, JsonNode> details, String type) { this(message, Optional.ofNullable(code), details, null, type); }\n  private IshError(String message, Optional<String> code, Map<String, JsonNode> details, Throwable cause, String type) {\n    super(message);\n    Optional.ofNullable(cause).ifPresent(this::initCause);\n    this.code = code.orElse(null);\n    this.details = details == null ? new LinkedHashMap<>() : details;\n    this.catalogueType = type;\n  }\n}\n")
        # details are Rust's answer (or, before a library is loaded, the loader's own), so text and integers are read with no library to ask
        kinds = {"string": ("String", "JsonNode::textValue", "Wire::str"), "integer": ("Long", "Wire::exact", "Wire::integer"), "number": ("Double", self.dec({"k": "number"}), "Wire::real"),
                 "boolean": ("Boolean", self.dec({"k": "boolean"}), "Wire::bool"), "object": ("Map<String, JsonNode>", "Wire.readMap(Wire::same)", "Wire.mapOf(Wire::same)"),
                 "array": ("List<JsonNode>", "Wire.readList(Wire::same)", "Wire.listOf(Wire::same)")}
        for cls, v in classes.items():
            n = f"{pascal(cls)}Error"
            d = f"{pascal(cls)}Details"
            comps = []
            for member, spec in v["details"].items():
                ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                ts = [x for x in ts if x != "null"]
                ty, dec, enc = kinds[ts[0]] if len(ts) == 1 else ("JsonNode", "Wire::same", "Wire::same")
                if spec.get("x-ish-type"):
                    ty, enc = spec["x-ish-type"], f"{spec['x-ish-type']}Codec::encode"
                    held = {"k": "type", "name": ty}
                    if spec.get("x-ish-list"):
                        ty, enc, held = f"List<{ty}>", f"Wire.listOf({enc})", {"k": "list", "of": held}
                    dec = self.dec(held)
                comps.append((ident(member), member, ty, dec, enc, spec.get("description", "")))
            if comps:
                cdefs = [(ty, name, f"The `{key}` detail.", "null") for name, key, ty, _, _, _ in comps]
                puts = "".join(f"    Wire.put(object, {lit(key)}, value.{getter(name)}(), {enc});\n" for name, key, _, _, enc, _ in comps)
                reads = "".join(f"    value.{setter(name)}(Wire.get(object, {lit(key)}, {dec}));\n" for name, key, _, dec, _, _ in comps)
                files[f"errors/{d}.java"] = (
                    head("errors") + ALL_IMPORTS + javadoc(f"The details of a {cls} error: each member is present when Rust sent it and it has its type.") + f"public final class {d} {{\n"
                    f"{constructors(d, cdefs)}\n"
                    f"  static JsonNode encode({d} value) {{\n    ObjectNode object = Wire.object();\n{puts}    return object;\n  }}\n\n"
                    f"  static {d} decode(JsonNode object) {{\n    {d} value = new {d}();\n{reads}    return value;\n  }}\n}}\n")
            files[f"errors/{n}.java"] = (
                head("errors") + ALL_IMPORTS + javadoc(v["doc"]) + f"public final class {n} extends IshError {{\n"
                + ("" if comps else f"  /** A {cls} error (code {v['default_code']}). */\n  public {n}(String message) {{\n    super(message, {lit(v['default_code'])}, {lit(cls)});\n  }}\n\n")
                + (f"  /** A {cls} error (code {v['default_code']}) with its details. */\n  public {n}(String message, {d} details) {{\n    super(message, {lit(v['default_code'])}, {lit(cls)});\n    given = details;\n  }}\n\n" if comps else "")
                + (f"  private {d} given; // the record of an error the caller made\n\n  @Override\n  public Map<String, JsonNode> getRawDetails() {{\n"
                   f"    return given == null ? super.getRawDetails() : Wire.readMap(Wire::same).apply(Wire.readEnvelope(io.github.ishharness.internal.Kernel.load().unionVariant(\"RecordDetails\", Wire.text({d}.encode(given)))).get(\"members\"));\n  }}\n\n" if comps else "")
                + f"  /** A {cls} error as an error answer carries it (built by the error table, `Wire.maker`). */\n  {n}(String message, String code, Map<String, JsonNode> details) {{\n    super(message, code, details, {lit(cls)});\n  }}\n"
                + (f"\n  /** The details of this error: the record the caller gave, or typed as Rust decides (`ish_ffi_error_details`; null when a required member is missing or of another kind). */\n  public {d} getDetails() {{\n"
                   f"    return given != null ? given : Optional.ofNullable(getCode()).flatMap(given -> Wire.readErrorDetails(given, getRawDetails())).map({d}::decode).orElse(null);\n  }}\n" if comps else "")
                + "}\n")
        return files

    # ---- the lifetime of the objects an operation hands to Rust ----
    def check_holds(self, classes: dict[str, str]) -> None:
        """Fails generation when an object an operation returns (the description's `result.kind == "object"`) or creates does not keep what it was given reachable:
        the receiver and every object parameter of the generated method are in its `pins_` (the options value carries every handle given in the request) and fenced until the native call returned. Nothing outlives the call: what Rust still
        uses afterwards it keeps itself (`handle.release`). A class with handle members keeps each in a field of its own."""
        problems = []
        for c in self.classes.values():
            text = classes.get(f"{c['name']}.java")
            if text is None:
                continue
            for m in c.get("methods", []):
                if m.get("internal") or m["result"]["kind"] != "object":
                    continue
                static = bool(m["static"])
                body = _impl_of(text, method_ident(m["name"]), static)
                where = f"{c['name']}.{m['name']}"
                pins = re.search(r"Object\[\] pins_ = \{(.*)\};", body or "")
                if body is None or pins is None or "reachabilityFence(pins_)" not in body:
                    problems.append(f"{where} does not pin its receiver and arguments")
                    continue
                held = [x.strip() for x in pins.group(1).split(",") if x.strip()]
                has_options = bool(m["options"]["host"] or m["options"]["members"])
                expected = ([] if static else ["this"]) + (["options"] if has_options else [])
                expected += [ident(p["name"]) for p in m["params"] if p["kind"] == "member" and (p.get("handle") or p["type"]["k"] not in ("string", "integer", "number", "boolean"))]
                problems += [f"{where}: {x} is not in its pins_" for x in expected if x not in held]
            for p in c["members"]:
                if p.get("handle") and c.get("constructible", True) and not c.get("internal"):
                    field = ident(p["name"])
                    if not re.search(rf"^  private (?:final )?[\w.<>\[\], ?]+ {field};", text, re.M) or f"this.{field} = " not in text:
                        problems.append(f"{c['name']} does not keep its {p['name']} handle member in a field")
        if problems:
            raise SystemExit("Java: an object does not keep what it was given reachable:\n  " + "\n  ".join(problems))

    # ---- the files ----
    def runtime_files(self) -> dict[str, str]:
        files = {}
        for name, pkg in RUNTIME_FILES.items():
            text = (HERE / "java" / f"{name}.java").read_text(encoding="utf-8")
            if name == "Session":
                text = text.replace("%%BLOCKING_CALL_MASK%%", f"0x{self.d['runtime']['session']['blocking_call_mask']:X}")
            if name == "Wire":
                text = text.replace("%%DATE_TYPES%%", ", ".join(t + ".class" for t in self.d["runtime"]["json_codec"]["java_date_types"]))
                text = text.replace("%%PLACEHOLDER%%", json.dumps(self.d["runtime"]["debug_text"]["placeholder"]))
            if name == "Cancellation":
                text = text.replace("%%WAIT%%", method_ident("wait"))
            if name == "Ish":
                text = text.replace("%%HANDLE_RELEASE_OPERATION%%", self.d["runtime"]["finalizers"]["operation"])
            if name == "Kernel":
                text = _library_lookup(text)
            files[(f"{pkg}/" if pkg else "") + f"{name}.java"] = BANNER + text
        return files

    def render(self) -> dict[str, str]:
        files = {}
        files.update(self.type_files())
        files.update(self.errors_files())
        files.update(self.runtime_files())
        files["internal/Native.java"] = native_java(self.d, self.header)
        classes = {path: pinned(text) for path, text in self.class_files().items()}
        self.check_holds(classes)
        files.update(classes)
        out = {f"src/main/java/{PKG.replace('.', '/')}/{k}": v for k, v in files.items()}
        # every retained-session entry point a generated file opens is bound by Native (its one table): a name that is not is a generation error
        import re as _re
        bound = set(_re.findall(r'"(ish_ffi_\w+)"', files["internal/Native.java"]))
        for path, text in files.items():
            for name in _re.findall(r'Calls\.open\("(ish_ffi_\w+)"', text):
                if name not in bound and path != "internal/Native.java":
                    raise SystemExit(f"{path} names {name}, which Native does not bind")
        return out


def _body(text: str, start: int) -> str:
    """The text of the method whose signature line starts at `start`: up to its closing brace line."""
    end = text.index("\n  }\n", start)
    return text[start:end]


def _impl_of(text: str, name: str, static: bool) -> str | None:
    """The body of the private implementation behind the public method `name` (the public forms only call it), or the public method itself when it is the implementation."""
    m = re.search(rf"^  public {'static ' if static else ''}[\w.<>\[\], ?]+ {re.escape(name)}\(", text, re.M)
    if not m:
        return None
    body = _body(text, m.start())
    call = re.search(r"return (\w+)\(", body)
    if "pins_" in body or not call:
        return body
    impl = re.search(rf"^  private (?:static )?[\w.<>\[\], ?]+ {call.group(1)}\(", text, re.M)
    return _body(text, impl.start()) if impl else None


def render_files(description: dict, header_text: str) -> dict[str, str]:
    return Emitter(description, header_text).render()


def dispatch_java(description: dict) -> str:
    """Conformance support: the typed operation layer called from an operation name and a JSON payload, and the typed value of any SDK type
    from JSON and back. The class sits in the SDK's root package (compiled with the runner) so the package-private operation layer is reachable."""
    arms, regs = [], []
    for m in description["operation_methods"]:
        rq, rs = m["request"], m["response"]
        request = f"{rq}Codec.decode(payload)" if rq else "payload"
        call = f"Ish.call({lit(m['op'])}, {f'{rq}Codec.encode({request})' if rq else request})"
        answer = f"{rs}Codec.encode(io.github.ishharness.conformance.Host.answered({lit(m['op'])}, {rs}Codec::decode, {call}))" if rs else call
        arms.append(f"      case {lit(m['op'])} -> {answer};\n")
    names = sorted(description["types"])

    def codec(name: str) -> str:
        if description["types"][name]["kind"] == "union":
            return f"Unions::decode{name}, Unions::encode{name}"
        return f"{name}Codec::decode, {name}Codec::encode"

    for start in range(0, len(names), 200):
        body = "".join(f"    reg({n}.class, {codec(n)});\n" for n in names[start:start + 200])
        regs.append(f"  private static void part{start // 200}() {{\n{body}  }}\n\n")
    calls = "".join(f"    part{i}();\n" for i in range(len(regs)))
    return (head() + ALL_IMPORTS + "import java.util.function.Function;\n\n"
            "/** Typed dispatch of the conformance runner: an operation name and a JSON payload become one call of the SDK's typed operation layer and its typed response again as JSON. Every request and response passes through the SDK's types. */\n"
            "public final class Dispatch {\n  private Dispatch() {}\n\n"
            "  private static final Map<Class<?>, Function<JsonNode, Object>> DECODERS = new HashMap<>();\n"
            "  private static final Map<Class<?>, Function<Object, JsonNode>> ENCODERS = new HashMap<>();\n\n"
            "  @SuppressWarnings(\"unchecked\")\n  private static <T> void reg(Class<T> type, Function<JsonNode, T> decoder, Function<T, JsonNode> encoder) {\n    DECODERS.put(type, decoder::apply);\n    ENCODERS.put(type, value -> encoder.apply((T) value));\n  }\n\n"
            + "".join(regs) + "  static {\n" + calls + "  }\n\n"
            "  /** The SDK type `type` decoded from JSON (an invalid value fails with the SDK's invalid_argument error). */\n"
            "  public static <T> T typed(Class<T> type, JsonNode value) {\n    return type.cast(DECODERS.get(type).apply(value));\n  }\n\n"
            "  /** An SDK value as JSON. */\n  public static JsonNode toJson(Object value) {\n    return io.github.ishharness.internal.Wire.folded(ENCODERS.get(value.getClass()).apply(value));\n  }\n\n"
            "  /** The typed call of an operation: what the generated operation does with its request, the answer's reading apart. */\n"
            "  public static Optional<JsonNode> call(String operation, JsonNode payload) {\n    return typedCall(operation, payload).map(io.github.ishharness.internal.Wire::folded);\n  }\n\n"
            "  private static Optional<JsonNode> typedCall(String operation, JsonNode payload) {\n    return Optional.ofNullable(switch (operation) {\n"
            + "".join(arms) + "      default -> null;\n    });\n  }\n}\n")
