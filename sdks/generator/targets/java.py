"""Java target: emits sdks/java (a Maven project) from the shared spec (see sdks/generator/spec.py).

Outputs (never edited by hand), package io.github.ishharness:
  src/main/java/.../NativeLib.java                FFM (java.lang.foreign) layer: one downcall wrapper per ish.h function the SDK
                                                   calls (the completion entry points among them) and the completion upcall stub (from ish.h)
  src/main/java/.../*.java                         one record or enum per schema type (Jackson, unset optionals never sent,
                                                   a Builder per record), `Ops` (one method per operation), handle types,
                                                   facades, IshException, typed host callbacks, workflow builder (from the specs)
  src/main/java/.../NativeLocator.java            native library lookup (explicit path, ISH_NATIVE_LIBRARY, java.library.path, jar resource)
  src/main/java/.../IshClient.java and friends    the agent-run adapter, Agent, ModelCascade
                                                   (targets/java_agent.py + targets/java_templates/)
  pom.xml                                          io.github.ish-harness:ish-harness, with the release profile

Hand-written code lives only in the kernel (src/main/java/.../Kernel.java, package-private, and Cancellation.java) and in src/test/.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from .java_agent import render_agent
from . import callbacks, java_host, java_forms, module_items, runner, sandboxes
from spec import COMPLETION_MODE_ENTRY_POINTS, split_param
from spec import (RequestFields, surface_value_types, surface_constants, surface_functions, canonical_enum_names, canonical_struct_names, RUST_INTERNAL, BANNER, facade_field_note, ENVELOPE_ERROR_FIELDS, HANDLE_CLOSE_OP, ROOT, camel, fn_short,
                  pascal, singular)

NAME = "java"
OUT = ROOT / "sdks/java"
PKG = "io.github.ishharness"
SRC = "src/main/java/io/github/ishharness"
OWNED_DIRS = (SRC,)  # every file here must be generated, except the hand-written kernel files
# The kernel shares the SDK package so that Kernel stays package-private (off the public surface); Cancellation is public.
HAND_WRITTEN = (SRC + "/Kernel.java", SRC + "/Cancellation.java")
HEAD = [BANNER, f"package {PKG};", ""]

JAVA_WORDS = set("""abstract assert boolean break byte case catch char class const continue default do double else enum extends final
finally float for goto if implements import instanceof int interface long native new package private protected public return short static
strictfp super switch synchronized this throw throws transient try void volatile while true false null var record yield sealed permits
clone finalize getClass hashCode notify notifyAll toString wait builder toBuilder extra""".split())
# type names that must not be reused for a generated top-level type: they would shadow java.lang/java.util names used by generated code
RESERVED_TYPES = set("""Object String Long Double Boolean Integer Number Character Void Class Record Enum Error Exception Override Process
Runtime Thread Module Package System Math Iterable Comparable Deprecated List Map Set Optional Collection Collections Arrays Objects
ArrayList HashMap LinkedHashMap TreeSet HostHandler McpServer A2ARouter ACPServer JsonNode JsonProperty JsonInclude JsonValue JsonCreator Ops OpNames IshJson IshException Registry
Callbacks StepHandler StorageConnector WorkflowStepStore AsyncStorageConnector AsyncStorageQuerier AsyncWorkflowStepStore AsyncAgentStream AsyncSseStream AsyncStream StreamEvent SseStream AgentCalls Kernel NativeLib Builder""".split())


def ident(name: str) -> str:
    out = camel(name)
    return out + "_" if out in JAVA_WORDS else out


def doc_text(text: str) -> str:
    """Schema or generator prose made safe inside a Javadoc comment (no HTML, inline tags or comment end)."""
    return text.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace("*/", "*&#47;").replace("@", "&#64;")


def javadoc(text: str, indent: str = "", params=()) -> str:
    """One Javadoc comment; params is a sequence of (name, prose) rendered as @param tags."""
    if not params:
        return f"{indent}/** {doc_text(text)} */"
    lines = [f"{indent}/**", f"{indent} * {doc_text(text)}", f"{indent} *"]
    lines += [f"{indent} * @param {name} {doc_text(' '.join(prose.split()))}" for name, prose in params]
    return "\n".join(lines + [f"{indent} */"])


def lit(value) -> str:
    """Java literal of a JSON scalar, typed like the boxed field it initialises."""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return f"{value}L"
    if isinstance(value, float):
        return f"{value}d"
    return json.dumps(value)


def file_text(lines) -> str:
    return "\n".join(lines).rstrip("\n") + "\n"


# --------------------------------------------------------------------------------------
# NativeLib.java (package-private), from ish.h only
# --------------------------------------------------------------------------------------


def native_layout(p) -> str:
    return "A"


def native_ret(ret: str):
    """(descriptor return layout or None for void, Java type of the wrapper)."""
    if ret == "char *":
        return "A", "byte[]"
    if ret == "int32_t":
        return "ValueLayout.JAVA_INT", "int"
    if ret == "uint32_t":
        return "ValueLayout.JAVA_INT", "long"
    if ret == "uint64_t":
        return "ValueLayout.JAVA_LONG", "long"
    if ret == "void":
        return None, "void"
    if "IshCancellationToken" in ret:
        return "A", "MemorySegment"
    raise SystemExit(f"unsupported return type {ret}")


# Completion-mode C types (spec.py leaves these entry points out of spec.protos).
COMPLETION_PARAM = {"const char *": "string", "ish_completion_callback": "notify", "ish_stream_callback": "cb", "void *": "user",
                    "const IshCancellationToken *": "token", "uint64_t": "u64", "uint32_t": "u32"}
# The plain ish.h functions the kernel and the generated code call (the ABI call, the response free, the ABI version, the
# native token of a completion entry point, the token ids of operations that take a `cancellation_token`, and completing a
# request). Nothing else of the header is bound except the completion entry points (completion_entries).
BOUND = {"ish_ffi_abi_version", "ish_ffi_call", "ish_ffi_free", "ish_ffi_cancellation_token_new", "ish_ffi_cancellation_token_cancel",
         "ish_ffi_cancellation_token_free", "ish_ffi_cancellation_token_create", "ish_ffi_cancellation_token_cancel_id",
         "ish_ffi_cancellation_token_release", "ish_ffi_callback_complete", "ish_ffi_callback_fail",
         "ish_ffi_callback_reject_async", "ish_ffi_callback_chunk"}


def completion_protos(spec):
    """(ret, name, params) of every completion-mode entry point in ish.h, params classified by COMPLETION_PARAM."""
    text = re.sub(r"typedef[^;]*;", "", re.sub(r"/\*.*?\*/", "", spec.header_text, flags=re.S), flags=re.S)
    out = []
    for m in re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", text, flags=re.S | re.M):
        ret, name, params = " ".join(m.group(1).split()), m.group(2), m.group(3).strip()
        if name not in COMPLETION_MODE_ENTRY_POINTS:
            continue
        plist = [] if params in ("", "void") else [split_param(p, i) for i, p in enumerate(params.split(","))]
        for p in plist:
            p.cls = COMPLETION_PARAM.get(p.ctype)
            if p.cls is None:
                raise SystemExit(f"unclassified completion-mode parameter {p.ctype!r} in {name}")
        out.append((ret, name, plist))
    return out


def completion_entries(spec):
    """The completion entry points the SDK runs: an envelope-returning call with a notify callback and no stream callback,
    the newest form only (an entry point with a `_v2` twin is skipped)."""
    protos = completion_protos(spec)
    names = {n for _, n, _ in protos}
    return [(r, n, p) for r, n, p in protos if r == "char *" and any(q.cls == "notify" for q in p)
            and not any(q.cls == "cb" for q in p) and n + "_v2" not in names]


def gen_native(spec):
    entries = {n for _, n, _ in completion_entries(spec)}
    protos = [x for x in spec.protos + completion_protos(spec) if x[1] in BOUND | entries]
    missing = BOUND - {n for _, n, _ in protos}
    if missing:
        raise SystemExit(f"ish.h no longer has {sorted(missing)}")
    L = [BANNER, f"package {PKG};", "", "import java.lang.foreign.*;", "import java.lang.invoke.MethodHandle;",
         "import java.lang.invoke.MethodHandles;", "",
         javadoc("The FFM layer: library loading, one wrapper per ish.h function the SDK calls and the completion callback stub. "
                 "It contains no behaviour beyond marshalling C types."),
         "final class NativeLib implements AutoCloseable {",
         javadoc("The ABI major version recorded in sdks/c/abi/operations.json.", "  "),
         f"  public static final int ABI_MAJOR = {spec.abi_major};",
         javadoc("The first ABI minor that has every operation and host-callback behaviour this SDK uses.", "  "),
         f"  public static final int ABI_MINOR = {spec.ops_doc['abi_version']['minor']};", "",
         javadoc("Receives every completion-mode notification (ish_completion_callback). The kernel installs it.", "  "),
         "  @FunctionalInterface", "  public interface Notifier {", "    void notify(long user, long id, String name, String args) throws Exception;", "  }", "",
         "  public static volatile Notifier notify;", "",
         "  private static final Linker LINKER = Linker.nativeLinker();",
         "  private static final AddressLayout A = ValueLayout.ADDRESS;",
         "  private static final MemorySegment NOTIFY = stub(\"cbNotify\", FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG, A, A, A));"]
    L += ["", "  // The library is pinned for the process lifetime: the Rust runtime owns Tokio and WASI threads that outlive any client, and a",
          "  // library unloaded under them crashes (certain on Windows). Closing a client releases client state only.",
          "  private final Arena arena = Arena.global();"]
    for ret, name, plist in protos:
        L.append(f"  private final MethodHandle _{fn_short(name)};")
    L += ["", "  // A path or a bare name goes to the system loader as given; a failure names what was tried and the loader's reason.",
          "  private static SymbolLookup lookup(String path, Arena arena) {", "    try {", "      return SymbolLookup.libraryLookup(path, arena);",
          "    } catch (IllegalArgumentException error) {",
          '      throw new IllegalStateException("Could not load the ISH native library \'" + path + "\': " + error.getMessage(), error);', "    }", "  }"]
    L += ["", javadoc("Loads the library at path (or a bare library name) and binds the ish.h functions the SDK calls.", "  "),
          "  public NativeLib(String path) {", "    SymbolLookup lib = lookup(path, arena);"]
    for ret, name, plist in protos:
        rl, _ = native_ret(ret)
        args = [{"u64": "ValueLayout.JAVA_LONG", "u32": "ValueLayout.JAVA_INT"}.get(p.cls, "A") for p in plist]
        fd = f"FunctionDescriptor.ofVoid({', '.join(args)})" if rl is None else f"FunctionDescriptor.of({', '.join([rl] + args)})"
        L.append(f'    _{fn_short(name)} = bind(lib, "{name}", {fd});')
    L += ["  }", "", javadoc("Releases nothing: the native library stays loaded for the process lifetime (see the arena note above).", "  "), "  @Override", "  public void close() {", "    // intentionally empty: the library is pinned", "  }", "",
          "  private static MethodHandle bind(SymbolLookup lib, String name, FunctionDescriptor descriptor) {",
          "    return LINKER.downcallHandle(lib.find(name).orElseThrow(() -> new IllegalStateException(\"missing symbol \" + name)), descriptor);",
          "  }", "",
          "  private static MemorySegment stub(String method, FunctionDescriptor descriptor) {",
          "    try {",
          "      var target = MethodHandles.lookup().findStatic(NativeLib.class, method, descriptor.toMethodType());",
          "      return LINKER.upcallStub(target, descriptor, Arena.global());",
          "    } catch (ReflectiveOperationException error) {", "      throw new ExceptionInInitializerError(error);", "    }", "  }", "",
          "  private static RuntimeException fail(Throwable error) {",
          "    return error instanceof RuntimeException runtime ? runtime : new IllegalStateException(error);", "  }", "",
          "  // Copies a UTF-8 buffer and appends the NUL terminator C expects.",
          "  private static MemorySegment z(Arena scope, byte[] utf8) {", "    MemorySegment copy = scope.allocate(utf8.length + 1L);",
          "    MemorySegment.copy(utf8, 0, copy, ValueLayout.JAVA_BYTE, 0, utf8.length);", "    return copy;", "  }", "",
          "  private static String text(MemorySegment pointer) {", "    return pointer.reinterpret(Long.MAX_VALUE).getString(0);", "  }", "",
          "  private byte[] take(MemorySegment response) throws Throwable {",
          "    if (response.address() == 0) throw new IllegalStateException(\"ISH returned a null response pointer.\");",
          "    MemorySegment all = response.reinterpret(Long.MAX_VALUE);", "    long length = 0;",
          "    while (all.get(ValueLayout.JAVA_BYTE, length) != 0) length++;",
          "    try {", "      return all.asSlice(0, length).toArray(ValueLayout.JAVA_BYTE);", "    } finally {",
          "      _free.invokeExact(response);", "    }", "  }", ""]
    for ret, name, plist in protos:
        if name == "ish_ffi_free":
            continue
        short = fn_short(name)
        params = [f"byte[] {ident(p.name)}" for p in plist if p.cls == "string"]
        if any(p.cls == "user" for p in plist):
            params.append("long user")
        params += [f"MemorySegment {ident(p.name)}" for p in plist if p.cls == "token"]
        params += [f"{'long' if p.cls == 'u64' else 'int'} {ident(p.name)}" for p in plist if p.cls in ("u64", "u32")]
        rl, jt = native_ret(ret)
        args = []
        for p in plist:
            if p.cls == "string":
                args.append(f"z(scope, {ident(p.name)})")
            elif p.cls == "user":
                args.append("MemorySegment.ofAddress(user)")
            elif p.cls in ("token", "u64", "u32"):
                args.append(ident(p.name))
            elif p.cls == "notify":
                args.append("NOTIFY")
            else:
                raise SystemExit(f"{name}: unsupported parameter class {p.cls!r}")
        call = f"_{short}.invokeExact({', '.join(args)})"
        body = {"byte[]": f"return take((MemorySegment) {call});", "int": f"return (int) {call};", "long": f"return (long) {call};" if rl == "ValueLayout.JAVA_LONG" else f"return Integer.toUnsignedLong((int) {call});",
                "MemorySegment": f"return (MemorySegment) {call};", "void": f"{call};"}[jt]
        L += [javadoc(f"Wraps {name}.", "  "), f"  public {jt} {camel(short)}({', '.join(params)}) {{",
              "    try (Arena scope = Arena.ofConfined()) {", f"      {body}", "    } catch (Throwable error) {", "      throw fail(error);", "    }", "  }", ""]
    L += ["  private static void cbNotify(long id, MemorySegment name, MemorySegment args, MemorySegment user) {", "    try {",
          "      notify.notify(user.address(), id, text(name), text(args));", "    } catch (Throwable ignored) {",
          "      // an exception must not unwind into Rust", "    }", "  }"]
    return file_text(L).rstrip("\n") + "\n}\n"


# --------------------------------------------------------------------------------------
# records and enums from JSON Schema
# --------------------------------------------------------------------------------------


class Types:
    def __init__(self):
        self.files = {}  # type name -> source text
        self.lower = set()
        self.fields = {}  # record name -> {json property: (component name, type, declared type, required)}
        self.enum_members = {}  # enum name -> {value: member}
        self.defs = {}  # $defs of the schema root being generated, for local $ref
        self.def_types = {}  # (definition name, canonical definition) -> (type, category)
        self.unions = {}  # type -> (definition name, definition, defs): oneOf definitions
        self.reserved = set(RESERVED_TYPES)
        self.direction = "request"  # of the operation payload root being generated
        self.shared = 0  # > 0 while generating a $defs type

    def unique(self, name):
        base, n = name, 2
        while name.lower() in self.lower or name in self.reserved:
            name = f"{base}{n}"
            n += 1
        self.lower.add(name.lower())
        return name

    def add_file(self, name, body_lines, imports=()):
        head = HEAD + [f"import {i};" for i in ("com.fasterxml.jackson.annotation.*", "com.fasterxml.jackson.databind.JsonNode", "java.util.*") + tuple(imports)] + [""]
        self.files[f"{SRC}/{name}.java"] = file_text(head + body_lines)

    def ref_type(self, reference):
        """Type of a local `#/$defs/<name>` reference. The same definition (by name and content) maps to one type even
        when several operation schemas repeat it, so the workflow graph types exist once."""
        name = reference.removeprefix("#/$defs/")
        definition = self.defs.get(name)
        if definition is None:
            raise SystemExit(f"unresolved schema reference {reference!r}")
        key = (name, json.dumps(definition, sort_keys=True))
        if key in self.def_types:
            return self.def_types[key]
        if "oneOf" in definition:
            cname = self.unique(pascal(name))
            self.def_types[key] = (cname, "struct")
            self.unions[cname] = (name, definition, self.defs)
            return self.def_types[key]
        self.shared += 1  # a $defs type may be used by requests and responses alike
        try:
            if definition.get("type") == "object" and definition.get("properties"):
                cname = self.unique(pascal(name))
                self.def_types[key] = (cname, "struct")
                self.record(cname, definition, reserved=True)
                return self.def_types[key]
            self.def_types[key] = self.java_type(definition, pascal(name))
            return self.def_types[key]
        finally:
            self.shared -= 1

    def root(self, name, schema, direction):
        """Record for an operation payload root; a response that is not restricted to a JSON object stays a JsonNode."""
        self.defs = schema.get("$defs", {})
        self.direction = direction
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        if direction == "response" and ts != ["object"]:
            return "JsonNode"
        return self.record(name, schema)

    def java_type(self, schema, hint):
        """Return (Java type, category); category is scalar|struct|list|map|any. `any` is `Object`: any JSON value going in,
        a Map/List/String/Number/Boolean/null coming back."""
        if schema is True or schema == {} or schema is None:
            return "Object", "any"
        if "x-ish-type" in schema:  # an already generated type (value_types.json)
            return schema["x-ish-type"], "struct"
        if "$ref" in schema:
            return self.ref_type(schema["$ref"])
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        nonnull = [x for x in ts if x != "null"]
        if len(nonnull) != 1:
            return "Object", "any"
        k = nonnull[0]
        if k == "string":
            vals = schema.get("enum", [])
            enum = [v for v in vals if isinstance(v, str)]
            if enum and all(isinstance(v, str) or v is None for v in vals):
                # one way for every enum, request or response: a value class that carries any string unchanged, so Rust (not the SDK)
                # judges a value it does not know and its error names the value exactly as every other SDK's does
                return self.enum(hint, enum), "scalar"
            return "String", "scalar"
        if k == "integer":
            return "Long", "scalar"
        if k == "number":
            return "Double", "scalar"
        if k == "boolean":
            return "Boolean", "scalar"
        if k == "array":
            return f"List<{self.element(schema.get('items'), hint + 'Item')}>", "list"
        if k == "object":
            if schema.get("properties"):
                return self.record(hint, schema), "struct"
            ap = schema.get("additionalProperties", True)
            inner = self.element(ap, hint + "Value") if isinstance(ap, dict) else "Object"
            return f"Map<String, {inner}>", "map"
        return "Object", "any"

    def element(self, schema, hint):
        return self.java_type(schema, hint)[0]

    def enum(self, name, values):
        name = self.unique(name)
        derived = name
        name = canonical_enum_names().get(derived, derived)
        if name != derived:
            if name.lower() in self.lower or name in self.reserved:
                raise SystemExit(f"canonical surface enum {name} (of {derived}) collides with another generated type")
            self.lower.add(name.lower())
        rows, seen = [], set()
        for v in values:
            member = re.sub(r"[^0-9A-Za-z_]+", "_", v).upper() or "EMPTY"
            if member[0].isdigit():
                member = "V_" + member
            while member in seen:
                member += "_"
            seen.add(member)
            rows.append((member, v))
        self.enum_members[name] = {v: m for m, v in rows}
        self.add_file(name, self.open_enum(name, rows))
        return name

    @staticmethod
    def open_enum(name, rows):
        """A set of strings as a value class (a request enum and a response enum alike): the known members are constants, and any
        other string is carried unchanged (to Rust, which validates it, or back to the caller from a newer Rust); it never fails here."""
        L = [javadoc("Generated from the Rust JSON Schema (a set of strings). The constants are the values Rust knows; fromValue carries any other string "
                     "unchanged and Rust validates it."), f"public final class {name} {{"]
        for m, v in rows:
            L += [f"  /** The schema string {json.dumps(v)}. */", f"  public static final {name} {m} = new {name}({json.dumps(v)});"]
        L += ["", f"  private static final List<{name}> VALUES = List.of(" + ", ".join(m for m, _ in rows) + ");", "",
              "  private final String value;", "", f"  private {name}(String value) {{", "    this.value = value;", "  }", "",
              "  /** The schema string. */", "  @JsonValue", "  public String value() {", "    return value;", "  }", "",
              "  /** The known values, in schema order. */", f"  public static {name}[] values() {{", f"    return VALUES.toArray(new {name}[0]);", "  }", "",
              "  /** The value for a schema string: the constant when it is a known value, else a value carrying the string for Rust to validate. */",
              "  @JsonCreator", f"  public static {name} fromValue(String value) {{",
              f"    for ({name} candidate : VALUES) if (candidate.value.equals(value)) return candidate;", f"    return new {name}(value);", "  }", "",
              "  @Override", "  public boolean equals(Object other) {", f"    return other instanceof {name} that && Objects.equals(value, that.value);", "  }", "",
              "  @Override", "  public int hashCode() {", "    return Objects.hashCode(value);", "  }", "",
              "  @Override", "  public String toString() {", "    return value;", "  }", "}"]
        return L

    def record(self, name, schema, reserved=False):
        if not reserved:
            name = self.unique(name)
        derived = name  # nested type names derive from the schema-derived name; the record takes its canonical surface name
        name = canonical_struct_names().get(derived, derived)
        if name != derived:
            if name.lower() in self.lower or name in self.reserved:
                raise SystemExit(f"canonical surface type {name} (of {derived}) collides with another generated type")
            self.lower.add(name.lower())
        props = schema.get("properties", {})
        required = set(schema.get("required", []))
        open_ = schema.get("additionalProperties", True) is not False
        used = {name, "extra", "builder", "toBuilder"}
        comps, rows, params = [], [], []
        self.fields[name] = RequestFields(name, lambda prop: (ident(prop), "Object", "Object", False))
        for pname in sorted(props):
            ps = props[pname]
            cname = ident(pname)
            while cname in used:
                cname += "_"
            used.add(cname)
            jt, cat = self.java_type(ps, derived + pascal(pname))
            is_req = pname in required
            include = "ALWAYS" if is_req else "NON_NULL"  # an unset optional member is never sent; a required one always is
            comps.append(f'@JsonProperty("{pname}") @JsonInclude(JsonInclude.Include.{include}) {jt} {cname}')
            params.append((cname, (ps.get("description") if isinstance(ps, dict) else None) or f"the {pname} member" + ("" if is_req else " (optional)")))
            default = ""
            if is_req and jt == "String":
                default = '""'
            elif is_req and cat == "list":
                default = "List.of()"
            elif is_req and cat == "map":
                default = "Map.of()"
            rows.append((cname, jt, default))
            self.fields[name][pname] = (cname, jt, jt, is_req)
        if open_:
            comps.append("@JsonAnySetter Map<String, Object> extra")
            params.append(("extra", "members the schema does not name"))
        tolerant = not open_ and (self.direction != "request" or reserved)  # shared $defs types may appear in responses; a newer Rust may add response members: ignore them; requests stay strict
        note = " The schema is open: members it does not name are kept in extra." if open_ else (" The schema is closed; members a newer Rust adds to this response are ignored." if tolerant else " The schema is closed: an unknown member is refused.")
        L = [javadoc("Generated from the Rust JSON Schema." + note, params=params)] + (["@JsonIgnoreProperties(ignoreUnknown = true)"] if tolerant else []) + [
             f"public record {name}(" + ("\n    " + ",\n    ".join(comps) + "\n" if comps else "") + ") {"]
        if open_:
            L += ["  /**", "   * Members the schema does not name.", "   *", "   * @return the unnamed members, or null", "   */", "  @JsonAnyGetter", "  public Map<String, Object> extra() {", "    return extra;", "  }", ""]
        L += ["  /**", "   * A mutable builder; every unset optional member stays unset (and is not sent).", "   *", "   * @return a new builder", "   */",
              "  public static Builder builder() {", "    return new Builder();", "  }", "",
              "  /**", "   * A builder initialised from this value.", "   *", "   * @return a builder holding this value's members", "   */",
              "  public Builder toBuilder() {", "    Builder $b = new Builder();"]
        L += [f"    $b.{c} = {c};" for c, _, _ in rows] + (["    $b.extra = extra;"] if open_ else [])
        L += ["    return $b;", "  }", ""]
        shorthand = schema.get("x-ish-string-shorthand")
        if shorthand:  # a bare string is the value naming only that member (Rust resolves the rest)
            member = self.fields[name][shorthand][0]
            L += ["  /**", f"   * The value naming only its {shorthand} (the schema's string shorthand): Rust resolves the rest.", "   *",
                  f"   * @param {member} the {shorthand}", f"   * @return the value naming only that {shorthand}", "   */",
                  f"  public static {name} from{pascal(shorthand)}(String {member}) {{",
                  f"    return builder().{member}(IshClient.AgentRules.required(\"{member}\", {member})).build();", "  }", ""]
        L += [f"  /** Builder of {{@link {name}}}. */", "  public static final class Builder {"]
        for c, jt, d in rows:
            L.append(f"    private {jt} {c}" + (f" = {d}" if d else "") + ";")
        if open_:
            L.append("    private Map<String, Object> extra;")
        L += ["", "    private Builder() {}", ""]
        for (c, jt, d), (_, prose) in zip(rows, params):
            L += ["    /**", f"     * Sets {c}.", "     *", f"     * @param value {doc_text(' '.join(prose.split()))}", "     * @return this builder", "     */",
                  f"    public Builder {c}({jt} value) {{", f"      this.{c} = value;", "      return this;", "    }", ""]
        if open_:
            L += ["    /**", "     * Sets the members the schema does not name.", "     *", "     * @param value the unnamed members", "     * @return this builder", "     */",
                  "    public Builder extra(Map<String, Object> value) {", "      this.extra = value;", "      return this;", "    }", ""]
        L += ["    /**", f"     * Builds the {name}.", "     *", "     * @return the value", "     */", f"    public {name} build() {{", f"      return new {name}(" + ", ".join([c for c, _, _ in rows] + (["extra"] if open_ else [])) + ");",
              "    }", "  }", "}"]
        self.add_file(name, L)
        return name


# --------------------------------------------------------------------------------------
# Fixed classes
# --------------------------------------------------------------------------------------

RUNTIME_JAVA = """\
{banner}
package {pkg};

import com.fasterxml.jackson.core.JsonFactory;
import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.core.StreamReadConstraints;
import com.fasterxml.jackson.core.json.JsonWriteFeature;
import com.fasterxml.jackson.databind.DeserializationFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;

/** JSON encoding shared by every generated type. */
final class IshJson {
  private IshJson() {}

  /** Unset optional members are omitted per property, enums travel as their schema strings and closed request schemas
   * refuse unknown members. Responses are forward compatible: a member a newer Rust adds is ignored and a new
   * enum value is carried as its string. Integers keep every digit (BigInteger beyond long); a non-finite double is written
   * as the bare token NaN, Infinity or -Infinity, which Rust rejects with invalid_argument. */
  public static final ObjectMapper MAPPER = new ObjectMapper(JsonFactory.builder().disable(JsonWriteFeature.WRITE_NAN_AS_STRINGS).build())
      .configure(DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES, true)
      .configure(DeserializationFeature.ACCEPT_FLOAT_AS_INT, false);

  static {
    MAPPER.getFactory().setStreamReadConstraints(StreamReadConstraints.builder().maxNestingDepth({json_max_depth})
        .maxStringLength(Integer.MAX_VALUE).maxNumberLength(10_000).build());
  }

  /** UTF-8 JSON of a value. */
  public static byte[] bytes(Object value) {
    try {
      return MAPPER.writeValueAsBytes(value);
    } catch (JsonProcessingException error) {
      throw new IshException("cannot encode request: " + error.getOriginalMessage(), null, error);
    }
  }

  /** JSON text of a value. */
  public static String text(Object value) {
    return new String(bytes(value), java.nio.charset.StandardCharsets.UTF_8);
  }

  /** Parses JSON text sent by Rust; an empty string is an empty object. */
  public static JsonNode parse(String text) {
    try {
      return MAPPER.readTree(text.isEmpty() ? "{}" : text);
    } catch (JsonProcessingException error) {
      throw new IshException("invalid JSON from Rust: " + error.getOriginalMessage(), text, error);
    }
  }

  /** A Callbacks.Handler that parses the arguments for handler and encodes its (settled) answer. */
  static Callbacks.Handler handler(Callbacks.JsonHandler handler) {
    return (name, args, cancellation) -> text(IshClient.settle(handler.handle(parse(args)), null));
  }

  /** The message of a failure, never null. */
  public static String message(Throwable error) {
    return error.getMessage() == null ? error.toString() : error.getMessage();
  }

  /** The failure report of a failed host callback (host-callbacks.json): compact JSON {"type", "message"} plus "code" and
   * "details" when the error is an IshException with a code. Rust parses and classifies it. */
  public static String failureReport(Throwable error) {
    ObjectNode report = MAPPER.createObjectNode().put("type", error.getClass().getSimpleName()).put("message", message(error));
    if (error instanceof IshException typed && typed.code() != null) {
      report.put("code", typed.code());
      if (typed.details() != null && typed.details().isObject()) report.set("details", typed.details());
    }
    return report.toString();
  }
}
"""

EXCEPTION_JAVA = """\
{banner}
package {pkg};

import com.fasterxml.jackson.databind.JsonNode;

/** A failure reported by the Rust core or by a host callback. Its properties mirror the error envelope:
 * {{"ok":false,"error":...,"code":...,"details":...}}. */
public class IshException extends RuntimeException {{
  private static final long serialVersionUID = 1L;
  private final String responseJson;
  private final String code;
  private final transient JsonNode details;

  /** A failure without a code. */
  public IshException(String message) {{
    this(message, null, null, null, null);
  }}

  /** The error a host raises: message, code, details and the exception that caused it (getCause). The kernel reports
   * code and details to Rust. */
  public IshException(String message, String code, JsonNode details, Throwable cause) {{
    this(message, null, code, details, cause);
  }}

  // A failure with a cause and no envelope.
  IshException(String message, Throwable cause) {{
    this(message, null, null, null, cause);
  }}

  // A failure; cause is a host-callback or decoding failure, when that is what stopped the call.
  IshException(String message, String responseJson, Throwable cause) {{
    this(message, responseJson, null, null, cause);
  }}

  // A failure with every envelope member.
  IshException(String message, String responseJson, String code, JsonNode details, Throwable cause) {{
    super(message, cause);
    this.responseJson = responseJson;
    this.code = code;
    this.details = details;
  }}

  // The raw envelope, when there was one (diagnostics).
  String responseJson() {{
    return responseJson;
  }}

  /** The envelope's "code" member. */
  public String code() {{
    return code;
  }}

  /** The envelope's "details" member. */
  public JsonNode details() {{
    return details;
  }}
{accessors}
  /** A details member, or null when the envelope has none. */
  JsonNode detail(String name) {{
    return details != null && details.isObject() && details.hasNonNull(name) ? details.get(name) : null;
  }}

  /** A text details member, or null. */
  String detailText(String name) {{
    JsonNode value = detail(name);
    return value != null && value.isTextual() ? value.textValue() : null;
  }}

  /** An integer details member, or null. */
  Long detailLong(String name) {{
    JsonNode value = detail(name);
    return value != null && value.canConvertToLong() && value.isIntegralNumber() ? value.longValue() : null;
  }}

  /** A numeric details member, or null. */
  Double detailDouble(String name) {{
    JsonNode value = detail(name);
    return value != null && value.isNumber() ? value.doubleValue() : null;
  }}

  /** A boolean details member, or null. */
  Boolean detailBoolean(String name) {{
    JsonNode value = detail(name);
    return value != null && value.isBoolean() ? value.booleanValue() : null;
  }}

  /** The typed exception of a failed envelope's code (crates/ish-core/schemas/error-codes.json); a code with no type, or none,
   * is an IshException. cause is the host exception kept under details.callback_id, if any. */
  static IshException fromEnvelope(String message, String responseJson, String code, JsonNode details, Throwable cause) {{
    return switch (code == null ? "" : code) {{
{cases}
      default -> new IshException(message, responseJson, code, details, cause);
    }};
  }}
}}
"""

OPS_HEAD = """\
{banner}
package {pkg};

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.JsonNode;
import java.nio.charset.StandardCharsets;
import java.util.*;

/** A loaded ISH core. Generated from Rust's operation manifest, JSON Schemas and C header: every method forwards to the
 * kernel and contains no behaviour of its own. */
public final class Ops implements AutoCloseable {{
  final Kernel kernel;

  static {{
    Kernel.report = IshJson::failureReport;
  }}

  /** Loads the native library found through ISH_NATIVE_LIBRARY, java.library.path or the jar's bundled native/&lt;os-arch&gt;/ resource. */
  public Ops() {{
    this(null);
  }}

  /** Loads the native library from the given path; null searches as {{@link #Ops()}} does. */
  public Ops(String libraryPath) {{
    kernel = new Kernel(libraryPath);
  }}

  /** The loaded library's encoded ABI version. */
  public long abiVersion() {{
    return kernel.lib.abiVersion();
  }}

  /** Marks this client closed; later calls fail. The native library itself stays loaded for the process lifetime. */
  @Override
  public void close() {{
    kernel.close();
  }}

  /** Calls any operation by name and returns the envelope's data. Prefer the typed methods. */
  public JsonNode invoke(String operation, Object payload) {{
    byte[] body = payload == null ? "{{}}".getBytes(StandardCharsets.UTF_8) : IshJson.bytes(payload);
    return decodeEnvelope(kernel.call(operation.getBytes(StandardCharsets.UTF_8), body));
  }}

  /** Calls an operation with an empty payload. */
  public JsonNode invoke(String operation) {{
    return invoke(operation, null);
  }}

  /** Calls any operation by name asynchronously on a background thread. */
  public CompletableFuture<JsonNode> invokeAsync(String operation, Object payload) {{
    return CompletableFuture.supplyAsync(() -> invoke(operation, payload));
  }}

  /** Calls an operation with an empty payload asynchronously on a background thread. */
  public CompletableFuture<JsonNode> invokeAsync(String operation) {{
    return invokeAsync(operation, null);
  }}

  <T> T call(String operation, Object request, Class<T> type) {{
    return decode(invoke(operation, request), type);
  }}

  static <T> T decode(JsonNode data, Class<T> type) {{
    try {{
      return IshJson.MAPPER.treeToValue(data, type);
    }} catch (JsonProcessingException | IllegalArgumentException error) {{
      throw new IshException("Rust returned data that does not match the published schema: " + error.getMessage(), data.toString(), error);
    }}
  }}

  static JsonNode decodeEnvelope(byte[] raw) {{
    return finish(new Kernel.Outcome(raw, new HashMap<>(), () -> {{}}));
  }}

  private static JsonNode member(JsonNode envelope, String name) {{
    return envelope != null && envelope.isObject() && envelope.hasNonNull(name) ? envelope.get(name) : null;
  }}

  private static String memberText(JsonNode envelope, String name) {{
    JsonNode value = member(envelope, name);
    return value == null ? null : value.isTextual() ? value.textValue() : value.toString();
  }}

  // Converts a native result into data or the typed IshException of the envelope's code, with Rust's error text verbatim. The
  // exception's cause is exactly the host exception kept under details.callback_id (from this call's requests or a retained
  // session's), and nothing when the envelope names no callback. An ok envelope is always the call's result.
  static JsonNode finish(Kernel.Outcome result) {{
    String text = new String(result.raw(), StandardCharsets.UTF_8);
    JsonNode envelope;
    try {{
      envelope = IshJson.MAPPER.readTree(result.raw());
    }} catch (java.io.IOException error) {{
      throw new IshException("invalid envelope: " + error.getMessage(), text, error);
    }}
    if (envelope != null && envelope.isObject() && envelope.path("ok").isBoolean() && envelope.get("ok").booleanValue()) {{
      if (!envelope.has("data")) throw new IshException("successful envelope without data", text, null);
      return envelope.get("data");
    }}
    String code = memberText(envelope, "code");
    JsonNode details = member(envelope, "details");
    JsonNode id = details == null ? null : details.get("callback_id");
    Throwable cause = id != null && id.isIntegralNumber() ? result.failure(id.longValue()) : null;
    throw IshException.fromEnvelope(memberText(envelope, "error"), text, code, details, cause);
  }}

  <T> T withToken(String operation, java.util.function.LongFunction<Object> request, Cancellation cancellation, Class<T> type) {{
    long token = kernel.lib.cancellationTokenCreate();
    Runnable unregister = cancellation == null ? () -> {{}} : cancellation.register(() -> kernel.lib.cancellationTokenCancelId(token));
    try {{
      return call(operation, request.apply(token), type);
    }} finally {{
      unregister.run();
      kernel.lib.cancellationTokenRelease(token);
    }}
  }}

  /** Releases a Rust handle ({close_op!r}). */
  void closeHandle(String id) {{
    invoke(OpNames.{close_const}, Map.of("handle", id));
  }}

"""

POM = """\
<?xml version="1.0" encoding="UTF-8"?>
<!-- Code generated by sdks/generator/generate.py; DO NOT EDIT. -->
<project xmlns="http://maven.apache.org/POM/4.0.0"
         xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
         xsi:schemaLocation="http://maven.apache.org/POM/4.0.0 https://maven.apache.org/xsd/maven-4.0.0.xsd">
  <modelVersion>4.0.0</modelVersion>
  <groupId>io.github.ish-harness</groupId>
  <artifactId>ish-harness</artifactId>
  <version>0.1.6</version>
  <name>ISH Java SDK</name>
  <description>Java FFM bindings for the ISH Rust C ABI.</description>
  <url>https://github.com/ish-harness/ish-harness/tree/main/sdks/java</url>
  <licenses>
    <license>
      <name>Apache License, Version 2.0</name>
      <url>https://www.apache.org/licenses/LICENSE-2.0.txt</url>
      <distribution>repo</distribution>
    </license>
  </licenses>
  <developers>
    <developer>
      <name>Harish Mashetty</name>
      <organization>ISH Harness</organization>
      <organizationUrl>https://github.com/ish-harness/ish-harness</organizationUrl>
    </developer>
  </developers>
  <scm>
    <connection>scm:git:https://github.com/ish-harness/ish-harness.git</connection>
    <developerConnection>scm:git:ssh://git@github.com/ish-harness/ish-harness.git</developerConnection>
    <url>https://github.com/ish-harness/ish-harness/tree/main/sdks/java</url>
  </scm>
  <properties>
    <maven.compiler.release>25</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
    <junit.version>5.11.4</junit.version>
  </properties>
  <dependencies>
    <dependency>
      <groupId>com.fasterxml.jackson.core</groupId>
      <artifactId>jackson-databind</artifactId>
      <version>2.18.11</version>
    </dependency>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>${junit.version}</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <resources>
      <resource>
        <directory>${project.basedir}/src/main/resources</directory>
      </resource>
      <resource>
        <directory>${project.basedir}/../../</directory>
        <targetPath>META-INF</targetPath>
        <includes><include>LICENSE</include></includes>
      </resource>
    </resources>
    <plugins>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-compiler-plugin</artifactId>
        <version>3.13.0</version>
        <configuration><parameters>true</parameters></configuration>
      </plugin>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.2</version>
        <configuration>
          <useModulePath>false</useModulePath>
          <useFile>false</useFile>
          <argLine>--enable-native-access=ALL-UNNAMED -XX:ErrorFile=target/hs_err_pid%p.log</argLine>
        </configuration>
      </plugin>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-source-plugin</artifactId>
        <version>3.4.0</version>
        <executions>
          <execution>
            <id>attach-sources</id>
            <goals><goal>jar</goal></goals>
          </execution>
        </executions>
      </plugin>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-javadoc-plugin</artifactId>
        <version>3.12.0</version>
        <executions>
          <execution>
            <id>attach-javadocs</id>
            <goals><goal>jar</goal></goals>
          </execution>
        </executions>
      </plugin>
    </plugins>
  </build>
  <profiles>
    <profile>
      <id>maven-central-release</id>
      <build>
        <plugins>
          <plugin>
            <groupId>org.apache.maven.plugins</groupId>
            <artifactId>maven-gpg-plugin</artifactId>
            <version>3.2.8</version>
            <executions>
              <execution>
                <id>sign-release-artifacts</id>
                <phase>verify</phase>
                <goals><goal>sign</goal></goals>
              </execution>
            </executions>
          </plugin>
          <plugin>
            <groupId>org.sonatype.central</groupId>
            <artifactId>central-publishing-maven-plugin</artifactId>
            <version>0.12.0</version>
            <extensions>true</extensions>
            <configuration>
              <publishingServerId>central</publishingServerId>
              <autoPublish>false</autoPublish>
            </configuration>
          </plugin>
        </plugins>
      </build>
    </profile>
  </profiles>
</project>
"""


# --------------------------------------------------------------------------------------
# Operations
# --------------------------------------------------------------------------------------


def const_name(op: str) -> str:
    return re.sub(r"[^0-9A-Za-z]+", "_", op).upper()


TOKEN_FIELD = "cancellation_token"  # a request member taking a token id from ish_ffi_cancellation_token_create


def gen_ops(spec, T):
    methods, consts, typed, names = [], [], {}, {}
    for op in spec.ops:
        key = ident(op)
        if key in names or const_name(op) in {c for c, _ in consts}:
            raise SystemExit(f"operation names collide: {op} / {names.get(key)}")
        names[key] = op
        consts.append((const_name(op), op))
    missing = [op for op in spec.ops if op not in spec.schemas]
    if missing:
        raise SystemExit(f"operations without a schema (the Java target emits typed methods only): {missing}")
    for op in spec.ops:
        sch = spec.schemas[op]
        pn = pascal(op)
        rq = T.root(pn + "Request", sch["request_schema"], "request")
        rs = T.root(pn + "Response", sch["response_schema"], "response")
        typed[op] = (rq, rs)
        optional = not sch["request_schema"].get("required")
        m = ident(op)
        if op in RUST_INTERNAL:  # Rust-internal: types and constant only, no public method
            continue
        if op in spec.host_ops:
            methods += java_host.host_method(op, rq, rs, m, const_name(op))
            continue
        methods += [javadoc(f"Calls Rust operation {op!r}.", "  "),
                    f"  public {rs} {m}({rq} request) {{", f"    return call(OpNames.{const_name(op)}, request, {rs}.class);", "  }", ""]
        if TOKEN_FIELD not in T.fields.get(rq, {}):
            methods += [javadoc(f"{m} on a worker thread.", "  "),
                        f"  public java.util.concurrent.CompletableFuture<{rs}> {m}Async({rq} request) {{",
                        f"    return IshClient.background(new IshClient.CancellationToken(), () -> {m}(request));", "  }", ""]
        if TOKEN_FIELD in T.fields.get(rq, {}):
            methods += [javadoc(f"Calls Rust operation {op!r}; cancelling cancellation (may be null) cancels the native token id Rust receives "
                                f"as {TOKEN_FIELD!r}.", "  "),
                        f"  public {rs} {m}({rq} request, Cancellation cancellation) {{",
                        f"    return withToken(OpNames.{const_name(op)}, id -> request.toBuilder().{T.fields[rq][TOKEN_FIELD][0]}(id).build(), cancellation, {rs}.class);",
                        "  }", ""]
            methods += java_forms.async_twins(m, rs, [f"{rq} request", "Cancellation cancellation"])
        if optional:
            methods += [javadoc(f"Calls Rust operation {op!r} with an empty request.", "  "),
                        f"  public {rs} {m}() {{", f"    return {m}({rq}.builder().build());", "  }", ""]
    if spec.host_ops:
        methods.append(java_host.ops_helper(spec))
    return methods, consts, typed


def gen_handles(spec, typed, T):
    """Returns (IshClient methods, {prefix: {type, takers: [(op, method, request, response, no_args)]}})."""
    """Handle types (one file each) and the Ops methods that create them."""
    schemas = spec.schemas
    creators = {}
    for op, sch in schemas.items():
        if "handle" in sch["response_schema"].get("properties", {}) and op not in RUST_INTERNAL:
            creators.setdefault(op.rsplit(".", 1)[0], []).append(op)
    prefixes = sorted(creators, key=lambda p: (-len(p), p))
    takers = {}
    for op, sch in sorted(schemas.items()):
        props = sch["request_schema"].get("properties", {})
        if "handle" not in props or props["handle"].get("type") != "string":
            continue
        owner = next((p for p in prefixes if op.startswith(p + ".")), None)
        if owner is None or op in creators.get(owner, []) or op in RUST_INTERNAL:
            continue
        takers.setdefault(owner, []).append(op)
    files, ops_methods, info = {}, [], {}
    for prefix in sorted(creators):
        tname = T.unique(pascal(prefix) + "Handle")
        L = [javadoc(f"A Rust-owned {prefix} handle; close releases it in Rust (operation {HANDLE_CLOSE_OP!r})."),
             f"final class {tname} implements AutoCloseable {{", "  private final IshClient client;", "  private final String id;",
             "  private final java.util.concurrent.atomic.AtomicBoolean closed = new java.util.concurrent.atomic.AtomicBoolean();", "",
             f"  {tname}(IshClient client, String id) {{", "    this.client = Functions.requireClient(client);", "    this.id = id;", "  }", "",
             "  /** The handle id Rust issued. */", "  public String id() {", "    return id;", "  }", "",
             "  /** Releases the handle in Rust; later calls are no-ops. */", "  @Override", "  public void close() {",
             "    if (closed.compareAndSet(false, true)) client.closeHandle(id);", "  }"]
        for op in takers.get(prefix, []):
            rq, rs = typed[op]
            meth = ident(op[len(prefix) + 1:])
            if meth in ("close", "id", "equals"):
                meth += "Op"
            free_required = [p for p in schemas[op]["request_schema"].get("required", []) if p != "handle"]
            hset = T.fields[rq]["handle"][0]
            info.setdefault(prefix, {"type": tname, "takers": []})["takers"].append((op, meth, rq, rs, not free_required and op not in spec.host_ops))
            if op in spec.host_ops:
                L += java_host.host_taker(op, meth, rq, rs, ident(op), hset)
                continue
            L += ["", javadoc(f"Calls {op!r} with this handle.", "  "), f"  public {rs} {meth}({rq} req) {{",
                  f"    return client.{ident(op)}(req.toBuilder().{hset}(id).build());", "  }"]
            if TOKEN_FIELD in T.fields[rq]:
                L += ["", javadoc(f"Calls {op!r} with this handle; cancelling cancellation (may be null) ends it in Rust.", "  "),
                      f"  public {rs} {meth}({rq} req, Cancellation cancellation) {{",
                      f"    return client.{ident(op)}(req.toBuilder().{hset}(id).build(), cancellation);", "  }"]
                L += [""] + java_forms.async_twins(meth, rs, [f"{rq} req", "Cancellation cancellation"])[:-1]
            if not free_required:
                L += ["", javadoc(f"Calls {op!r} with this handle and no other member.", "  "), f"  public {rs} {meth}() {{",
                      f"    return {meth}({rq}.builder().build());", "  }"]
        L.append("}")
        T.add_file(tname, L)
        for op in creators[prefix]:
            rq, rs = typed[op]
            optional = not schemas[op]["request_schema"].get("required")
            handle_optional = "handle" not in schemas[op]["response_schema"].get("required", [])
            getter = T.fields[rs]["handle"][0]
            value = (f'Optional.ofNullable({ident(op)}(req).{getter}()).orElseThrow(() -> new IshException("{op} returned no handle"))'
                     if handle_optional else f"{ident(op)}(req).{getter}()")
            ops_methods += [javadoc(f"Calls {op!r} and wraps the returned handle.", "  "), f"  {tname} {ident(op)}Handle({rq} req) {{",
                            f"    return new {tname}(this, {value});", "  }", ""]
            if optional:
                ops_methods += [f"  {tname} {ident(op)}Handle() {{", f"    return {ident(op)}Handle({rq}.builder().build());", "  }", ""]
    return ops_methods, info


def facade_constructor_fields(f, typed, T, hc):
    """[(json name, component name, Java type, required)] of the facade's constructor_fields; required when any request
    that carries the member requires it."""
    carriers = [typed[m["op"]][0] for m in f["methods"]] + [hc[c["entry"]]["req"] for c in f.get("callback_methods", [])]
    if f.get("graph"):
        carriers.append(hc[f["graph"]["run"]]["req"])
    out = []
    for prop in f.get("constructor_fields", []):
        recs = [r for r in carriers if prop in T.fields.get(r, {})]
        comp, jt, _, _ = T.fields[recs[0]][prop]
        out.append((prop, comp, jt, any(T.fields[r][prop][3] for r in recs)))
    return out


def constructor_variants(cinfo):
    """All constructor members, then (when some are optional) the required ones only."""
    variants = [cinfo]
    required = [c for c in cinfo if c[3]]
    if len(required) != len(cinfo):
        variants.append(required)
    return variants


def constructor_args(cinfo, variant):
    """Forwarding arguments from a shorter constructor: an omitted optional member is null."""
    given = {c for _, c, _, _ in variant}
    return "".join(f", {c}" if c in given else f", ({t}) null" for _, c, t, _ in cinfo)


def fields_helper(rq, rf, cinfo, taken, helpers, T):
    """A private helper filling the constructor's members into a request that leaves them unset (empty for strings)."""
    helper = f"with{rq}Fields"
    if helper in taken:
        return helper
    taken.add(helper)
    helpers += [f"  private {rq} {helper}({rq} req) {{", f"    {rq} r = req == null ? {rq}.builder().build() : req;", f"    {rq}.Builder b = r.toBuilder();"]
    for prop, c, t, _ in cinfo:
        if prop in rf:
            g = rf[prop][0]
            unset = f"r.{g}() == null || r.{g}().isEmpty()" if t == "String" else f"r.{g}() == null"
            want = rf[prop][1]
            # An enum generated for the same field of another request converts by its schema string.
            value = f"{c} == null ? null : {want}.fromValue({c}.value())" if want != t and want in T.enum_members and t in T.enum_members else c
            helpers.append(f"    if ({unset}) b.{g}({value});")
    helpers += ["    return b.build();", "  }", ""]
    return helper


def facade_uses_handle(cls, f, uk, owner_cls, typed, schemas, T, cinfo, doc):
    """Class head and constructors of a facade carrying a handle of a kind another facade owns (spec key uses_handle)."""
    uses = f["uses_handle"]
    kind = uses["kind"]
    cop = uk["close"]
    crq, _ = typed[cop]
    L = [javadoc(doc + f" It carries a Rust {kind} handle that {owner_cls} owns: the handle member of every request is filled by the facade. "
                 f"Constructed over a {owner_cls}, it borrows that handle and close leaves it open; created (or wrapped with fromHandle), "
                 "it owns the handle and close releases it."),
         f"public final class {cls} implements AutoCloseable, RustHandle {{", "  private final IshClient client;", "  private final String handle;",
         "  private final boolean ownsHandle;"] + [f"  private final {t} {c};" for _, c, t, _ in cinfo]
    L += ["  private final java.util.concurrent.atomic.AtomicBoolean closed = new java.util.concurrent.atomic.AtomicBoolean();", ""]
    cparams = "".join(f", {t} {c}" for _, c, t, _ in cinfo)
    L += [f"  private {cls}(boolean ownsHandle, IshClient client, String handle{cparams}) {{", '    this.client = Functions.requireClient(client);',
          "    this.handle = handle;", "    this.ownsHandle = ownsHandle;"] + [f"    this.{c} = {c};" for _, c, _, _ in cinfo] + ["  }"]
    full = "".join(f", {c}" for _, c, _, _ in cinfo)
    if uses["create"]:
        op = uk["creator"]
        rq, rs = typed[op]
        hget = T.fields[rs]["handle"][0]
        opened = f"client.{ident(op)}(request).{hget}()"
        if "handle" not in schemas[op]["response_schema"].get("required", []):
            opened = f'Optional.ofNullable({opened}).orElseThrow(() -> new IshException("{op} returned no handle"))'
        L += ["", f"  private static String open(IshClient client, {rq} source) {{", f"    {rq} request = source == null ? {rq}.builder().build() : source;",
              f"    return {opened};", "  }"]
    for variant in constructor_variants(cinfo):
        vparams = "".join(f", {t} {c}" for _, c, t, _ in variant)
        fwd = constructor_args(cinfo, variant)
        if uses["create"]:
            op = uk["creator"]
            rq, _ = typed[op]
            L += ["", javadoc(f"Calls Rust operation {op!r} and owns the returned {kind} handle. A null req is an empty request.", "  "),
                  f"  public {cls}(Ops client{vparams}, {rq} req) {{", f"    this(true, client, open(client, req){fwd});", "  }"]
            if not schemas[op]["request_schema"].get("required"):
                L += ["", javadoc(f"Calls Rust operation {op!r} with an empty request and owns the returned {kind} handle.", "  "),
                      f"  public {cls}(Ops client{vparams}) {{", f"    this(client{''.join(f', {c}' for _, c, _, _ in variant)}, ({rq}) null);", "  }"]
        own = ident(camel(kind))
        if uses["create"]:  # a facade that only borrows has one borrowing constructor: the owner's client is its client
            L += ["", javadoc(f"Borrows the {kind} handle of {own}; close leaves it open.", "  "),
                  f"  public {cls}(Ops client{vparams}, {owner_cls} {own}) {{", f'    this(false, client, IshClient.AgentRules.required("{own}", {own}).handle(){fwd});', "  }"]
        L += ["", javadoc(f"Borrows the {kind} handle of {own} and calls through its client; close leaves the handle open.", "  "),
              f"  public {cls}({owner_cls} {own}{vparams}) {{", f'    this(false, IshClient.AgentRules.required("{own}", {own}).ops(), {own}.handle(){fwd});', "  }",
              "", javadoc(f"Wraps a {kind} handle Rust already issued; close releases it.", "  "),
              f"  public static {cls} fromHandle(IshClient client, String handle{vparams}) {{", f"    return new {cls}(true, client, handle{fwd});", "  }"]
    L += ["", "  /** The Rust handle id. */", "  @Override", "  public String handle() {", "    return handle;", "  }", "",
          "  /** True when close releases the handle (this facade created or wrapped it). */", "  boolean ownsHandle() {", "    return ownsHandle;", "  }", "",
          javadoc(f"Releases an owned Rust handle (operation {cop!r}); a borrowed handle stays open. Later calls are no-ops.", "  "), "  @Override",
          "  public void close() {", f"    if (closed.compareAndSet(false, true) && ownsHandle) client.{ident(cop)}({crq}.builder().{T.fields[crq][uk['request_field']][0]}(handle).build());", "  }"]
    return L


def facade_request(rq, rf, hk, cinfo, T, taken, helpers, source):
    """Expression filling the facade's handle and constructor members into the request expression source."""
    expr = source
    if {p for p, _, _, _ in cinfo} & set(rf):
        expr = f"{fields_helper(rq, rf, cinfo, taken, helpers, T)}({expr})"
    if hk and hk["request_field"] in rf:
        expr = f"{expr}.toBuilder().{rf[hk['request_field']][0]}(handle).build()"
    return expr


CT = "IshClient.CancellationToken"


def facade_callback_method(c, entry, hk, cinfo, T, taken, helpers):
    """Spec callback_methods: <name> (blocking) and <name>Async, each taking a Callbacks.JsonHandler or an
    IshClient.HostStepExecutor (the asynchronous handler: its stage is awaited on the step's handler thread under a token of
    its own request, cancelled with the caller's token or when Rust abandons the request), each with and without the
    IshClient.CancellationToken that cancels the Rust call."""
    if c.get("reserved"):
        return facade_reserved_callback_method(c, entry, hk, cinfo, T, taken, helpers)
    if entry["dispatch"].get("by") != "step_name":
        raise SystemExit(f"callback method {c['name']}: only entry points dispatched by step_name are supported")
    name = ident(c["name"])
    native = name + "Native"
    for n in (name, name + "Async", native):
        if n in taken:
            raise SystemExit(f"callback method {n} collides")
        taken.add(n)
    rq, rs = entry["req"], entry["resp"]
    rf = T.fields[rq]
    ret, tail = (rs, "") if c["result"] == "*" else (T.fields[rs][c["result"]][2], f".{T.fields[rs][c['result']][0]}()")
    filled = facade_request(rq, rf, hk, cinfo, T, taken, helpers, "req")
    L = ["", f"  private {ret} {native}({rq} req, Callbacks.Handler handler, {CT} cancellation) {{",
         "    Cancellation signal = new Cancellation();",
         "    AutoCloseable subscription = cancellation == null ? null : cancellation.onCancel(signal::cancel);", "    try {",
         f"      return client.{camel(entry['base'])}Raw({filled}, Map.of(\"*\", handler), signal){tail};", "    } finally {", "      release(subscription);", "    }", "  }", ""]
    L += [javadoc(f"Runs Rust entry point {entry['base']}, blocking; execute's stage is awaited on the step's handler thread under a token of that request "
                  "(cancelled with the given token or when Rust abandons the request); a stage still pending in a blocking call is refused by Rust "
                  "(async_handler_in_sync_call). Cancelling the token (may be null) cancels the step in Rust and execute's stage.", "  "),
          f"  public {ret} {name}({rq} req, IshClient.HostStepExecutor execute, {CT} cancellation) {{",
          '    IshClient.AgentRules.required("execute", execute);', f"    {CT} token = cancellation == null ? new {CT}() : cancellation;",
          f"    return {native}(req, (step, args, request) -> {{", f"      {CT} attempt = new {CT}();",
          "      AutoCloseable link = token.onCancel(attempt::cancel);", "      Runnable unlink = request.register(attempt::cancel);", "      try {",
          "        return IshJson.text(IshClient.awaitStage(execute.execute(IshJson.parse(args), attempt), attempt));", "      } finally {",
          "        release(link);", "        unlink.run();", "      }", "    }, token);", "  }", "",
          javadoc(f"{name} without a cancellation token.", "  "),
          f"  public {ret} {name}({rq} req, IshClient.HostStepExecutor execute) {{", f"    return {name}(req, execute, null);", "  }", "",
          javadoc("Runs the step on this thread; execute receives the step input. Cancelling the token (may be null) cancels the Rust step.", "  "),
          f"  public {ret} {name}({rq} req, Callbacks.JsonHandler execute, {CT} cancellation) {{",
          '    IshClient.AgentRules.required("execute", execute);', f"    return {native}(req, IshJson.handler(execute), cancellation);", "  }", "",
          javadoc(f"{name} without a cancellation token.", "  "),
          f"  public {ret} {name}({rq} req, Callbacks.JsonHandler execute) {{", f"    return {name}(req, execute, null);", "  }", ""]
    for cb in ("IshClient.HostStepExecutor", "Callbacks.JsonHandler"):
        L += [javadoc(f"{name} on a worker thread; cancelling the future or the token (may be null) cancels the step in Rust.", "  "),
              f"  public java.util.concurrent.CompletableFuture<{ret}> {name}Async({rq} req, {cb} execute, {CT} cancellation) {{",
              f"    {CT} token = cancellation == null ? new {CT}() : cancellation;",
              f"    return IshClient.background(token, () -> {name}(req, execute, token));", "  }", "",
              javadoc(f"{name}Async without a cancellation token.", "  "),
              f"  public java.util.concurrent.CompletableFuture<{ret}> {name}Async({rq} req, {cb} execute) {{", f"    return {name}Async(req, execute, null);", "  }", ""]
    return L[:-1]


def facade_reserved_callback_method(c, entry, hk, cinfo, T, taken, helpers):
    """Spec callback_methods with `reserved`: execute serves the callback and one optional host function per reserved name
    (null: not registered, Rust decides) the reserved callback of that name; the registered member names the request's
    dispatch member and the reserved names served. <name> (blocking) and <name>Async, each over Callbacks.JsonHandler or
    IshClient.HostStepExecutor functions, with and without a cancellation token."""
    name = ident(c["name"])
    native = name + "Native"
    for n in (name, name + "Async", native):
        if n in taken:
            raise SystemExit(f"callback method {n} collides")
        taken.add(n)
    rq, rs = entry["req"], entry["resp"]
    rf = T.fields[rq]
    d = entry["dispatch"]
    reg, by = rf[d["registered_field"]][0], rf[d["by"]][0]
    ret, tail = (rs, "") if c["result"] == "*" else (T.fields[rs][c["result"]][2], f".{T.fields[rs][c['result']][0]}()")
    filled = facade_request(rq, rf, hk, cinfo, T, taken, helpers, "req")
    params = [(r, camel(r.removeprefix("__ish_"))) for r in c["reserved"]]
    names = ", ".join(n for _, n in params)
    cancel = entry["cancelable"]
    body = ['    IshClient.AgentRules.required("execute", execute);', "    Map<String, Callbacks.Handler> handlers = new HashMap<>();",
            '    handlers.put("*", IshJson.handler(execute));', f"    boolean listed = req.{reg}() != null;",
            f"    List<String> registered = listed ? new ArrayList<>(req.{reg}()) : new ArrayList<>(List.of(req.{by}()));"]
    for r, n in params:
        body += [f"    if ({n} != null) {{", f"      handlers.put({json.dumps(r)}, IshJson.handler({n}));",
                 f"      if (!listed) registered.add({json.dumps(r)});", "    }"]
    body += [f"    {rq} request = {filled}.toBuilder().{reg}(registered).build();"]
    if cancel:
        body += ["    Cancellation signal = new Cancellation();",
                 "    AutoCloseable subscription = cancellation == null ? null : cancellation.onCancel(signal::cancel);", "    try {",
                 f"      return client.{camel(entry['base'])}Raw(request, handlers, signal){tail};", "    } finally {", "      release(subscription);", "    }"]
    else:
        body += ["    if (cancellation != null) cancellation.throwIfCancelled();",
                 f"    return client.{camel(entry['base'])}Raw(request, handlers){tail};"]
    jp = "".join(f"Callbacks.JsonHandler {n}, " for _, n in params)
    L = ["", f"  private {ret} {native}({rq} req, Callbacks.JsonHandler execute, {jp}{CT} cancellation) {{", *body, "  }", ""]
    ex_fns = ", ".join(f"{n} == null ? null : input -> IshClient.awaitStage({n}.execute(input, token), token)" for _, n in params)
    ep = "".join(f"IshClient.HostStepExecutor {n}, " for _, n in params)
    L += [javadoc(f"Runs {c['entry']}, blocking; execute serves the callback and {names} (null: not registered, Rust decides) the reserved callback "
                  "of the same name; their stages are awaited there (a stage still pending in a blocking call is refused by Rust)."
                  + (" Cancelling the token (may be null) cancels the stages and the call in Rust." if cancel else ""), "  "),
          f"  public {ret} {name}({rq} req, IshClient.HostStepExecutor execute, {ep}{CT} cancellation) {{",
          '    IshClient.AgentRules.required("execute", execute);', f"    {CT} token = cancellation == null ? new {CT}() : cancellation;",
          f"    return {native}(req, input -> IshClient.awaitStage(execute.execute(input, token), token), {ex_fns}{', ' if ex_fns else ''}token);", "  }", "",
          javadoc(f"{name} without a cancellation token.", "  "),
          f"  public {ret} {name}({rq} req, IshClient.HostStepExecutor execute" + "".join(f", IshClient.HostStepExecutor {n}" for _, n in params) + ") {",
          f"    return {name}(req, execute, {names}, null);", "  }", "",
          javadoc(f"Runs the call on this thread; execute serves the callback and {names} (null: not registered) the reserved callback of the same name."
                  + (" Cancelling the token (may be null) cancels the call in Rust." if cancel else " A cancelled token (may be null) stops it before it starts."), "  "),
          f"  public {ret} {name}({rq} req, Callbacks.JsonHandler execute, {jp}{CT} cancellation) {{", f"    return {native}(req, execute, {names}, cancellation);", "  }", "",
          javadoc(f"{name} without a cancellation token.", "  "),
          f"  public {ret} {name}({rq} req, Callbacks.JsonHandler execute" + "".join(f", Callbacks.JsonHandler {n}" for _, n in params) + ") {",
          f"    return {name}(req, execute, {names}, null);", "  }", ""]
    nulls = ", ".join("null" for _ in params)
    for cb in ("IshClient.HostStepExecutor", "Callbacks.JsonHandler"):
        L += [javadoc(f"{name} serving only the callback (no reserved callback registered).", "  "),
              f"  public {ret} {name}({rq} req, {cb} execute) {{", f"    return {name}(req, execute, " + ", ".join(f"({cb}) null" for _ in params) + ");", "  }", "",
              javadoc(f"{name}Async serving only the callback (no reserved callback registered).", "  "),
              f"  public java.util.concurrent.CompletableFuture<{ret}> {name}Async({rq} req, {cb} execute) {{",
              f"    return {name}Async(req, execute, " + ", ".join(f"({cb}) null" for _ in params) + ");", "  }", ""]
    for cb, ps in (("IshClient.HostStepExecutor", ep), ("Callbacks.JsonHandler", jp)):
        L += [javadoc(f"{name} on a worker thread; cancelling the future or the token (may be null) cancels the call in Rust.", "  "),
              f"  public java.util.concurrent.CompletableFuture<{ret}> {name}Async({rq} req, {cb} execute, {ps}{CT} cancellation) {{",
              f"    {CT} token = cancellation == null ? new {CT}() : cancellation;",
              f"    return IshClient.background(token, () -> {name}(req, execute, {names}, token));", "  }", "",
              javadoc(f"{name}Async without a cancellation token.", "  "),
              f"  public java.util.concurrent.CompletableFuture<{ret}> {name}Async({rq} req, {cb} execute" + "".join(f", {cb} {n}" for _, n in params) + ") {",
              f"    return {name}Async(req, execute, {names}, null);", "  }", ""]
    return L[:-1]


def facade_graph(g, hc, typed, hk, cinfo, T, taken, helpers):
    """Spec key graph: the facade keeps a graph (built with the generated graph builder) and the step callbacks registered
    inline, validates it with g['validate'] and runs it through the run entry point's handlers path."""
    run = hc[g["run"]]
    rq, rs = run["req"], run["resp"]
    rf = T.fields[rq]
    gtype = rf["graph"][1]
    builder = gtype + "Builder"
    gf = T.fields[gtype]
    ntype = gf["nodes"][1][len("List<"):-1]
    nf = T.fields[ntype]
    ce = gf["conditional_edges"][1][len("Map<String, "):-1]
    btype = T.fields[ce]["branches"][1][len("List<"):-1]
    rtype = gf["reducers"][1][len("Map<String, "):-1]
    vop = g["validate"]
    vrq, vrs = typed[vop]
    handlers = camel(run["base"]) + "Handlers"
    names = ["entry", "addStep", "addStepAsync", "addJoinStep", "addJoinStepAsync", "addMapStep", "addMapStepAsync", "addEdge", "addParallel",
             "addConditional", "setReducer", "maxSteps", "compensateOnFailure", "graph", "validate", "run", "runAsync", "raiseOnPendingApproval", "node"]
    clash = set(names) & taken
    if clash:
        raise SystemExit(f"graph builder methods collide: {sorted(clash)}")
    taken.update(names)
    pending_field = "raise_on_pending_approval"
    if pending_field not in rf:
        raise SystemExit(f"{g['run']} request has no {pending_field!r}")
    filled = facade_request(rq, rf, hk, cinfo, T, taken, helpers, f"{rq}.builder().{rf['graph'][0]}(graph.build()).{rf['initial_state'][0]}(initialState)"
                            f".{rf[pending_field][0]}(raiseOnPendingApproval).build()")
    kind_t = nf["kind"][1]
    kinds = T.enum_members[kind_t]
    F = {p: nf[p][0] for p in ("id", "kind", "handler", "join", "items_path", "output_key", "max_concurrency", "max_visits", "requires_approval", "compensate")}
    unary = f"java.util.function.UnaryOperator<{ntype}.Builder>"
    step_k, map_k = f"{kind_t}.{kinds['step']}", f"{kind_t}.{kinds['map_fan_out']}"
    join = f"node -> node.{F['join']}(true)"
    mapped = (f"node -> node.{F['items_path']}(itemsPath).{F['output_key']}(options != null && options.outputKey() != null ? options.outputKey() : outputKey)"
              f".{F['max_concurrency']}(maxConcurrency)")
    opt = "WorkflowStepOptions options"
    L = ["", f"  private final {builder} graph = new {builder}();",
         "  private final Map<String, StepHandler> stepHandlers = new java.util.concurrent.ConcurrentHashMap<>();",
         "  private volatile Boolean raiseOnPendingApproval;", "",
         f"  private SELF node(String id, {kind_t} kind, StepHandler handler, {opt}, {unary} fields) {{",
         '    HostHandlers.callable("handler", handler);', "    stepHandlers.put(id, handler);",
         f"    {ntype}.Builder node = {ntype}.builder().{F['id']}(id).{F['kind']}(kind).{F['handler']}(id);",
         f"    if (options != null) node = node.{F['max_visits']}(options.maxVisits()).{F['requires_approval']}(options.requiresApproval())"
         f".{F['compensate']}(options.compensate()).{F['output_key']}(options.outputKey());",
         "    graph.addNode(fields.apply(node).build());", "    return this;", "  }", "",
         "  private static StepHandler blocking(Callbacks.JsonHandler handler) {", '    IshClient.AgentRules.required("handler", handler);',
         "    return (name, input) -> IshClient.settle(handler.handle(input), null);", "  }", "",
         "  private static StepHandler async(Callbacks.AsyncJsonHandler handler) {", '    IshClient.AgentRules.required("handler", handler);',
         "    return (name, input) -> IshClient.settle(handler.handle(input), null);", "  }", "",
         "  /** Sets the entry node. */", "  public SELF entry(String stepId) {", "    graph.entry(stepId);", "    return this;", "  }", ""]
    for suffix, cb, wrap in (("", "Callbacks.JsonHandler", "blocking"), ("Async", "Callbacks.AsyncJsonHandler", "async")):
        how = "handler" if not suffix else "an asynchronous handler"
        L += [f"  /** Appends a step node served by {how}, registered under the node id; options may be null. */",
              f"  public SELF addStep{suffix}(String id, {cb} handler, {opt}) {{", f"    return node(id, {step_k}, {wrap}(handler), options, node -> node);", "  }", "",
              f"  /** Appends a join step node (it waits for every parallel branch) served by {how}. */",
              f"  public SELF addJoinStep{suffix}(String id, {cb} handler, {opt}) {{", f"    return node(id, {step_k}, {wrap}(handler), options, {join});", "  }", "",
              f"  /** Appends a map_fan_out node running {how} once per item at itemsPath, collecting results under outputKey; maxConcurrency may be null. */",
              f"  public SELF addMapStep{suffix}(String id, {cb} handler, String itemsPath, String outputKey, Long maxConcurrency, {opt}) {{",
              f"    return node(id, {map_k}, {wrap}(handler), options, {mapped});", "  }", ""]
    L += ["  /** Adds an edge. */", "  public SELF addEdge(String from, String to) {", "    graph.addEdge(from, to);", "    return this;", "  }", "",
         "  /** Adds parallel edges: every target runs, then the join node. */", "  public SELF addParallel(String from, String... targets) {",
         "    graph.addParallelEdge(from, targets);", "    return this;", "  }", "",
         "  /** Routes from to the first branch whose condition holds, else to defaultTo. */",
         f"  public SELF addConditional(String from, List<{btype}> branches, String defaultTo) {{",
         f"    graph.setConditionalEdge(from, {ce}.builder().{T.fields[ce]['branches'][0]}(branches).{T.fields[ce]['default'][0]}(defaultTo).build());", "    return this;", "  }", "",
         "  /** Sets how parallel branches merge a state field. */", f"  public SELF setReducer(String field, {rtype} reducer) {{",
         "    graph.setReducer(field, reducer);", "    return this;", "  }", "",
         "  /** Caps the steps one run may execute. */", "  public SELF maxSteps(long value) {", "    graph.maxSteps(value);", "    return this;", "  }", "",
         "  /** Runs the compensation handlers of completed steps when the run fails. */", "  public SELF compensateOnFailure(boolean enabled) {",
         "    graph.compensateOnFailure(enabled);", "    return this;", "  }", "",
         "  /** The graph assembled so far. */", f"  public {gtype} graph() {{", "    return graph.build();", "  }", "",
         javadoc(f"Validates the graph with Rust operation {vop!r}.", "  "), f"  public {vrs} validate() {{",
         f"    return client.{ident(vop)}({vrq}.builder().{T.fields[vrq]['graph'][0]}(graph.build()).build());", "  }", "",
         javadoc(f"Sets the run request's {pending_field!r}: when true Rust fails a run that pauses for approval with "
                 "ApprovalRequiredException (code approval_required) instead of returning the pending outcome; null leaves Rust's default.", "  "),
         "  public SELF raiseOnPendingApproval(Boolean enabled) {", "    raiseOnPendingApproval = enabled;", "    return this;", "  }", "",
         "  /** Runs the graph from initialState; each node's handler serves it. */", f"  public {rs} run(Object initialState) {{",
         "    return run(initialState, null);", "  }", ""]
    run_body = [javadoc(f"Runs the graph through {handlers} (Rust entry point {g['run']}). Cancelling cancellation (may be null) stops the run in Rust before "
                        "its next step. Parallel and map steps may run concurrently; handlers must be thread-safe.", "  "),
                f"  public {rs} run(Object initialState, Cancellation cancellation) {{",
                f"    return client.{handlers}({filled}, new LinkedHashMap<>(stepHandlers), null, cancellation == null ? new Cancellation() : cancellation);", "  }", "",
                "  /** run on a worker thread: its step handlers may complete asynchronously; cancelling the future or cancellation stops the run in Rust. */",
                f"  public java.util.concurrent.CompletableFuture<{rs}> runAsync(Object initialState, Cancellation cancellation) {{",
                "    Cancellation signal = cancellation == null ? new Cancellation() : cancellation;",
                "    return IshClient.background(new IshClient.CancellationToken(signal, null), () -> run(initialState, signal));", "  }", "",
                "  /** runAsync with no cancellation of its own. */",
                f"  public java.util.concurrent.CompletableFuture<{rs}> runAsync(Object initialState) {{",
                "    return runAsync(initialState, null);", "  }"]
    return L + run_body


def gen_functions(spec, typed, T):
    """`Functions`: the stateless module functions of surface/functions.json, static methods without a client: they run on
    the process-wide native library (one client opened on first use)."""
    if "functions" in T.lower:
        raise SystemExit("Functions collides with a schema type")
    T.lower.add("functions")
    L = [javadoc("The stateless module functions: one Rust operation each, on the process-wide native library."), "public final class Functions {",
         "  private Functions() {}", "", "  private static final class Process {", "    static final IshClient CLIENT = new IshClient();", "  }", "",
         "  /** The client of the process-wide native library (opened on first use). */", "  static IshClient processClient() {", "    return Process.CLIENT;", "  }", "",
         "  /** A host object that is no client has no native library to ask Rust: the SDK's one error type reports it (plumbing, not a portable rule). */",
         "  static IshClient requireClient(IshClient client) {", "    if (client == null) throw new IshException(\"client is required\");", "    return client;", "  }", ""]
    for fn in surface_functions():
        op, res = fn["op"], fn["result"]
        if op is None:  # the generic entry point
            name = ident(fn["name"])
            L += [javadoc("Calls any Rust operation by name on the process-wide native library and returns its data.", "  "),
                  f"  public static JsonNode {name}(String operation, Object payload) {{", "    return Process.CLIENT.invoke(operation, payload);", "  }", "",
                  javadoc(f"{name} with no payload.", "  "), f"  public static JsonNode {name}(String operation) {{", "    return Process.CLIENT.invoke(operation);", "  }", ""]
            continue
        rq, rs = typed[op]
        required = bool(spec.schemas[op]["request_schema"].get("required"))
        ret = rs if res == "*" else T.fields[rs][res][2]
        tail = "" if res == "*" else f".{T.fields[rs][res][0]}()"
        name = ident(fn["name"])
        L += [javadoc(f"Calls Rust operation {op!r} on the process-wide native library." + facade_field_note(spec.schemas[op]["response_schema"], res), "  "),
              f"  public static {ret} {name}({rq} request) {{", f"    return Process.CLIENT.{ident(op)}(request){tail};", "  }", ""]
        if not required:
            L += [javadoc(f"{name} with no request fields.", "  "), f"  public static {ret} {name}() {{", f"    return {name}({rq}.builder().build());", "  }", ""]
    for c in surface_constants():
        jv = f'"{c["value"]}"' if c["type"] == "string" else str(c["value"]).lower()
        L += [javadoc(f"Module constant {c['name']!r} (sdks/generator/surface/functions.json).", "  "),
              f"  public static final {'String' if c['type'] == 'string' else 'boolean'} {c['name'].upper()} = {jv};", ""]
    L += module_items.java(spec) + ["}"]
    T.add_file("Functions", L)
    T.add_file("AgentDelegation", [
        javadoc("The delegation state (Rust's delegation object) of the thread: set by a host subagent call or withDelegation, forwarded by the agent requests built on it."),
        "public final class AgentDelegation {", "  private AgentDelegation() {}", "",
        "  private static final ThreadLocal<JsonNode> AMBIENT = new ThreadLocal<>();", "",
        javadoc("Restores the delegation in effect before withDelegation; close it on the thread that opened it.", "  "),
        "  public interface DelegationScope extends AutoCloseable {", "    @Override", "    void close();", "  }", "",
        javadoc("Runs on this thread with delegation (Rust's delegation object) until the scope closes: agent requests built here forward it to Rust, which enforces the depth and cycle rules.", "  "),
        "  public static DelegationScope withDelegation(JsonNode delegation) {", "    JsonNode previous = AMBIENT.get();",
        "    if (delegation == null) AMBIENT.remove();", "    else AMBIENT.set(delegation.deepCopy());", "    return () -> {",
        "      if (previous == null) AMBIENT.remove();", "      else AMBIENT.set(previous);", "    };", "  }", "",
        javadoc("The delegation in effect on this thread (set by a host subagent call or withDelegation), or null.", "  "),
        "  public static JsonNode delegationFromContext() {", "    JsonNode delegation = AMBIENT.get();",
        "    return delegation == null ? null : delegation.deepCopy();", "  }", "",
        "  static JsonNode ambient() {", "    return AMBIENT.get();", "  }", "}"])


def gen_facades(spec, typed, T, hc):
    """Host classes from the Rust-owned facade spec: one generated method per spec method, plus the constructors,
    callback methods and graph builder the spec's uses_handle, constructor_fields, callback_methods and graph keys ask for."""
    fs, schemas = spec.facades, spec.schemas
    kinds = fs["handle_kinds"]
    owner = {f["handle_kind"]: cls for cls, f in fs["facades"].items() if f["handle_kind"]}

    def literal(record, prop, value):
        jt = T.fields[record][prop][1]
        return f"{jt}.{T.enum_members[jt][value]}" if jt in T.enum_members else lit(value)

    index = []
    for cls, f in sorted(fs["facades"].items()):
        if cls.lower() in T.lower or cls in T.reserved:
            raise SystemExit(f"facade {cls} collides with a schema type")
        T.lower.add(cls.lower())
        kind = f["handle_kind"]
        k = kinds.get(kind) if kind else None
        doc = "Generated from sdks/c/abi/facades.json: each method forwards one Rust operation."
        defaults = f.get("request_defaults", [])
        props_out = f.get("constructor_response_properties", {})
        dtype = f"{cls}Defaults"
        if defaults:
            # A record (with a builder) of request members the host sets once; each request that leaves one unset gets it.
            carrier = next(m["op"] for m in f["methods"] if defaults[0] in T.fields[typed[m["op"]][0]])
            carrier_props = schemas[carrier]["request_schema"]["properties"]
            T.lower.add(dtype.lower())
            T.record(dtype, {"properties": {d: carrier_props[d] for d in defaults}, "additionalProperties": False}, reserved=True)
        uses = f.get("uses_handle")
        uk = kinds[uses["kind"]] if uses else None
        hk = k or uk
        cinfo = facade_constructor_fields(f, typed, T, hc)
        if cinfo and (k or defaults):
            raise SystemExit(f"facade {cls}: constructor_fields with an owned handle kind or request_defaults is not supported")
        if uses:
            L = facade_uses_handle(cls, f, uk, owner[uses["kind"]], typed, schemas, T, cinfo, doc)
        elif cinfo:
            L = [javadoc(doc + " It holds no Rust handle; the constructor's request members fill requests that leave them unset."),
                 f"public final class {cls} {{", "  private final IshClient client;"] + [f"  private final {t} {c};" for _, c, t, _ in cinfo]
            for variant in constructor_variants(cinfo):
                params = "".join(f", {t} {c}" for _, c, t, _ in variant)
                if len(variant) == len(cinfo):
                    L += ["", f"  public {cls}(Ops client{params}) {{", '    this.client = Functions.requireClient(client);']
                    L += [f"    this.{c} = {c};" for _, c, _, _ in cinfo] + ["  }"]
                else:
                    L += ["", f"  public {cls}(Ops client{params}) {{", f"    this(client{constructor_args(cinfo, variant)});", "  }"]
        elif not k:
            L = [javadoc(doc + " It holds no Rust handle."), f"public final class {cls} {{", "  private final IshClient client;"]
            if defaults:
                L += [f"  private final {dtype} defaults;"]
            L += ["", f"  public {cls}(IshClient client) {{", f"    this(client, {dtype}.builder().build());" if defaults else "    this.client = Functions.requireClient(client);", "  }"]
            if defaults:
                L += ["", javadoc("Request members this facade fills in when a request leaves them unset.", "  "),
                      f"  public {cls}(IshClient client, {dtype} defaults) {{", "    this.client = Functions.requireClient(client);",
                      f"    this.defaults = defaults == null ? {dtype}.builder().build() : defaults;", "  }"]
        else:
            op = k["creator"]
            rq, rs = typed[op]
            hfields = f.get("constructor_handle_fields", {})
            cop = k["close"]
            crq, _ = typed[cop]
            needs_req = bool(schemas[op]["request_schema"].get("required"))
            # the owner facade parameter is named after its handle kind (`persistence`), as in every SDK
            others = [(prop, owner[kd], kd) for prop, kd in hfields.items()]
            oparams = "".join(f", {oc} {ident(kd)}" for prop, oc, kd in others)
            ocall = "".join(f", {ident(kd)}" for prop, _, kd in others)
            links = "".join(f".{T.fields[rq][prop][0]}({ident(kd)} != null ? {ident(kd)}.handle() : request.{T.fields[rq][prop][0]}())" for prop, _, kd in others)
            hget = T.fields[rs]["handle"][0]
            nohandle = "handle" not in schemas[op]["response_schema"].get("required", [])
            opened = f"client.{ident(op)}(request).{hget}()"
            if nohandle:
                opened = f'Optional.ofNullable({opened}).orElseThrow(() -> new IshException("{op} returned no handle"))'
            if props_out:
                # The creator's response is kept so the facade can expose some of its fields (e.g. a resolved directory).
                opened_handle = f"created.{hget}()"
                if nohandle:
                    opened_handle = f'Optional.ofNullable({opened_handle}).orElseThrow(() -> new IshException("{op} returned no handle"))'
                opened = f"client.{ident(op)}(request)"
            L = [javadoc(doc + f" It owns a Rust {kind} handle: the handle member of every request is filled by the facade and close releases it."),
                 f"public final class {cls} implements AutoCloseable, RustHandle {{", "  private final IshClient client;", "  private final String handle;"]
            for prop, field in props_out.items():
                L += [f"  private final {T.fields[rs][field][1]} {ident(prop)};"]
            L += ["  private final java.util.concurrent.atomic.AtomicBoolean closed = new java.util.concurrent.atomic.AtomicBoolean();", "",
                 javadoc(f"Calls Rust operation {op!r} and owns the returned handle. A null req is an empty request.", "  "),
                 f"  {'private' if not schemas[op]['request_schema'].get('properties') else 'public'} {cls}(IshClient client, {rq} req{oparams}) {{",
                 f"    this(client, open(client, req{ocall}));", "  }", ""]
            if props_out:
                L += ["  private " + f"{cls}(IshClient client, {rs} created) {{", "    this.client = Functions.requireClient(client);", f"    this.handle = {opened_handle};"]
                L += [f"    this.{ident(prop)} = created.{T.fields[rs][field][0]}();" for prop, field in props_out.items()] + ["  }", ""]
            if not needs_req:
                L += [javadoc(f"Calls Rust operation {op!r} with an empty request and owns the returned handle.", "  "),
                      f"  public {cls}(IshClient client) {{", f"    this(client, ({rq}) null" + "".join(f", ({oc}) null" for _, oc, _ in others) + ");", "  }", ""]
            # Private, so a String second argument (new Sandbox(ops, "dir")) cannot silently bind to handle wrapping.
            L += [f"  private {cls}(IshClient client, String handle) {{",
                  "    this.client = Functions.requireClient(client);", "    this.handle = handle;"] + [f"    this.{ident(prop)} = null;" for prop in props_out] + ["  }", "",
                  javadoc("Wraps a handle Rust already issued; close releases it.", "  "),
                  f"  public static {cls} fromHandle(IshClient client, String handle) {{", f"    return new {cls}(client, handle);", "  }", "",
                  f"  private static {rs if props_out else 'String'} open(IshClient client, {rq} source{oparams}) {{",
                  f"    {rq} request = source == null ? {rq}.builder().build() : source;"]
            if others:
                L += [f"    request = request.toBuilder(){links}.build();"]
            L += [f"    return {opened};", "  }", "", "  /** The Rust handle id. */", "  @Override", "  public String handle() {", "    return handle;", "  }", "",
                  "  // The client this facade calls through (a facade borrowing this handle calls through it too).", "  Ops ops() {", "    return client;", "  }", ""]
            for prop, field in props_out.items():
                L += [javadoc(f"The {field!r} field of the creator's response; null when Rust returned none.", "  "), f"  public {T.fields[rs][field][1]} {ident(prop)}() {{",
                      f"    return {ident(prop)};", "  }", ""]
            L += [
                  javadoc(f"Releases the Rust handle (operation {cop!r}); later calls are no-ops.", "  "), "  @Override", "  public void close() {",
                  f"    if (closed.compareAndSet(false, true)) client.{ident(cop)}({crq}.builder().{T.fields[crq][k['request_field']][0]}(handle).build());", "  }"]
            if f.get("host_engine"):
                eng = f["host_engine"]
                L += ["", javadoc("Installs the host policy engine (answering a Boolean, a decision object, or a CompletionStage of either): Rust keeps it "
                                  "on this handle (ish_ffi_host_callback_open) and the *WithEngine methods ask it when given no handler. Returns this policy.", "  "),
                      "  public " + cls + " withEngine(IshClient.PolicyEvaluator engine) {", '    IshClient.AgentRules.required("engine", engine);',
                      f'    client.hostCallbackOpen(HostCallbackOpenRequest.builder().owner(handle).handler("{eng}").build(),',
                      f'        Map.of("{eng}", (name, args, cancellation) -> IshJson.text(IshClient.settle(engine.evaluate(IshJson.parse(args)), null))));',
                      "    return this;", "  }"]
        taken = {cls, "handle", "close", "fromHandle", "ops", "ownsHandle", "release", "awaitStage"} | {c for _, c, _, _ in cinfo}
        if cinfo:  # accessors for the constructor's request members
            for _, c, t, _ in cinfo:
                L += ["", javadoc(f"The {c} this facade fills into requests that leave it unset.", "  "), f"  public {t} {c}() {{", f"    return {c};", "  }"]
        helpers = []
        cnames = {prop for prop, _, _, _ in cinfo}
        for m in f["methods"]:
            op = m["op"]
            if op in RUST_INTERNAL:  # Rust-internal operations get no public method, facades included
                continue
            rq, rs = typed[op]
            rf = T.fields[rq]
            required = set(schemas[op]["request_schema"].get("required", []))
            fixed = m.get("fixed", {})
            hf = hk["request_field"] if hk and hk["request_field"] in rf and (uses or op.startswith(hk["owned_prefix"])) else None
            free = [p for p in rf if p != hf and p not in fixed]
            free_required = [p for p in free if p in required and p not in cnames]
            res = m["result"]
            if res is None:
                ret = "void"
            elif res == "*":
                ret = rs
            else:
                if rs not in T.fields:
                    raise SystemExit(f"facade {cls}.{m['name']}: response of {op} is not an object record")
                ret = T.fields[rs][res][2]
            name = ident(m["name"])
            if name in taken:
                raise SystemExit(f"facade {cls}: method {name} collides")
            taken.add(name)
            sets = ({hf: "handle"} if hf else {}) | {p: literal(rq, p, v) for p, v in fixed.items()}
            chain = "".join(f".{rf[p][0]}({v})" for p, v in sets.items())
            tail = "" if res in (None, "*") else f".{T.fields[rs][res][0]}()"

            def method(param, source):
                call = f"client.{ident(op)}({source}){tail}"
                return [f"  public {ret} {name}({param}) {{", f"    {'' if ret == 'void' else 'return '}{call};", "  }"]

            if defaults and free and any(d in rf for d in defaults):
                helper = f"with{rq}Defaults"
                if helper not in taken:
                    taken.add(helper)
                    helpers.append(f"  private {rq} {helper}({rq} req) {{")
                    helpers.append(f"    {rq} r = req == null ? {rq}.builder().build() : req;")
                    helpers.append(f"    {rq}.Builder b = r.toBuilder();")
                    for d in defaults:
                        if d in rf:
                            c = rf[d][0]
                            helpers.append(f"    if (r.{c}() == null) b.{c}(defaults.{c}());")
                    helpers += ["    return b.build();", "  }", ""]
            if cnames & set(rf):
                helper = fields_helper(rq, rf, cinfo, taken, helpers, T)
            reqexpr = f"{helper}(req)" if (defaults and free and any(d in rf for d in defaults)) or (cnames & set(rf)) else "req"
            note = " The handle member is set by the facade." if hf and free else ""
            handlers = m.get("handlers", [])
            if handlers:
                # facades.json `handlers`: the operation runs through ish_ffi_call_with_handlers (the Ops host-op method)
                hnames = [ident(camel(h)) for h in handlers]
                src = (f"{rq}.builder(){chain}.build()" if not free
                       else (f"({reqexpr} == null ? {rq}.builder().build() : {reqexpr}).toBuilder(){chain}.build()" if sets else reqexpr))
                rparam = [] if not free else [f"{rq} req"]
                hparams = [f"HostHandler {h}" for h in hnames]
                cancel = "Cancellation"
                L += ["", javadoc(f"Calls Rust operation {op!r} through ish_ffi_call_with_handlers.{note}"
                                  + facade_field_note(spec.schemas[op]["response_schema"], res) + " " + ", ".join(hnames)
                                  + " (null: not registered, Rust decides) serves the host handler of the same name; cancelling the "
                                  "cancellation (null: none) cancels the call in Rust.", "  "),
                      f"  public {ret} {name}({', '.join(rparam + hparams + [cancel + ' cancellation'])}) {{",
                      "    HostHandlers handlers = new HostHandlers();"]
                for h, raw in zip(hnames, handlers):
                    L += [f'    if ({h} != null) handlers.add("{raw}", {h});']
                L += [f"    {'' if ret == 'void' else 'return '}client.{ident(op)}({src}, handlers, cancellation){tail};", "  }", "",
                      javadoc(f"{name} without a cancellation.", "  "),
                      f"  public {ret} {name}({', '.join(rparam + hparams)}) {{",
                      f"    {'' if ret == 'void' else 'return '}{name}({', '.join((['req'] if free else []) + hnames + ['null'])});", "  }", ""]
                L += java_forms.async_twins(name, ret, rparam + hparams + [cancel + " cancellation"])[:-1]
                continue
            L += ["", javadoc(f"Calls Rust operation {op!r}.{note}" + facade_field_note(spec.schemas[op]["response_schema"], res), "  ")]
            if not free:
                L += method("", f"{rq}.builder(){chain}.build()")
            else:
                L += method(f"{rq} req", f"{reqexpr}.toBuilder(){chain}.build()" if sets else reqexpr)
                if TOKEN_FIELD in rf:
                    # the cancellable form, and its asynchronous twin (the call may wait, as events.poll does)
                    source = f"{reqexpr}.toBuilder(){chain}.build()" if sets else reqexpr
                    L += ["", javadoc(f"{name} with a cancellation: cancelling it ends the call in Rust.", "  "),
                          f"  public {ret} {name}({rq} req, Cancellation cancellation) {{",
                          f"    {'' if ret == 'void' else 'return '}client.{ident(op)}({source}, cancellation){tail};", "  }", ""]
                    L += java_forms.async_twins(name, ret, [f"{rq} req", "Cancellation cancellation"])[:-1]
                    taken.add(name + "Async")
                if not free_required:
                    empty = f"{helper}({rq}.builder().build())" if cnames & set(rf) else f"{rq}.builder().build()"
                    L += [""] + method("", f"{empty}.toBuilder(){chain}.build()" if sets else empty)
        for c in f.get("callback_methods", []):
            L += facade_callback_method(c, hc[c["entry"]], hk, cinfo, T, taken, helpers)
        if f.get("graph"):
            L += [line.replace(" SELF ", f" {cls} ") for line in facade_graph(f["graph"], hc, typed, hk, cinfo, T, taken, helpers)]
        if uses or f.get("callback_methods") or f.get("graph"):
            L += ["", "  private static void release(AutoCloseable resource) {", "    if (resource == null) return;", "    try {", "      resource.close();",
                  "    } catch (Exception ignored) {", "      // a cancellation subscription releases nothing that can fail", "    }", "  }"]
        if helpers:
            L += [""] + helpers[:-1]
        L.append("}")
        T.add_file(cls, L)
        index.append(cls)
    return index


# --------------------------------------------------------------------------------------
# Host callbacks: the Callbacks class and one Ops method per completion entry point
# --------------------------------------------------------------------------------------

# The completion entry point whose host-callbacks.json entry (a classic entry point's) types the request and response.
TYPED_BY = {"ish_ffi_call_with_completion_handlers": "ish_ffi_call_with_handlers"}

CALLBACKS = """\
{banner}
package {pkg};

import com.fasterxml.jackson.databind.JsonNode;

/** Host handler shapes. A handler of an Ops completion entry point is a Callbacks.Handler: it receives the request name, its
 * arguments JSON and the Cancellation of that request (Rust's cancel notice or the call's cancellation fires it and
 * interrupts the handler's thread), and returns the result as JSON text. */
public interface Callbacks {{
  /** Serves one completion request: its name, arguments JSON and Cancellation in, the result JSON text out. An exception
   * fails the request with its failure report (Rust keeps it under the request id). */
  @FunctionalInterface public interface Handler {{
    String handle(String name, String args, Cancellation cancellation) throws Exception;
  }}

  /** Serves a JSON request: returns a JSON-encodable answer (or null), or a CompletionStage of one (awaited, see
   * IshClient.awaitStage), so one handler shape serves both synchronous and asynchronous hosts. */
  @FunctionalInterface public interface JsonHandler {{
    Object handle(JsonNode request) throws Exception;
  }}
  /** Serves a JSON request asynchronously: the CompletionStage of a JSON-encodable answer (or null). */
  @FunctionalInterface public interface AsyncJsonHandler {{
    java.util.concurrent.CompletionStage<?> handle(JsonNode request) throws Exception;
  }}

}}
"""


def host_persistence_request(T, spec):
    """The typed HostPersistenceRequest (with its hook and entity-type enums) every persistence hook receives, from
    host-callbacks.json callbacks.host_persistence (lenient: a newer Rust minor may add fields and values)."""
    names = spec.host["entry_point_families"]["agent_run"]["dispatch"]["reserved_names"]
    (name,) = [n for n, r in names.items() if r.get("selected_by") == "hook"]
    for vname, vschema in surface_value_types().items():
        T.root(vname, vschema, "response")
    return T.root("HostPersistenceRequest", spec.host["callbacks"][names[name]["arguments"]]["request_schema"], "response")


def host_entry_types(T, spec):
    entries = {}
    # an entry point is cancelable when its completion twin takes a native token
    twins = {TYPED_BY.get(n, n.removesuffix("_completion")): pl for _, n, pl in completion_entries(spec)}
    for fn, entry in sorted(spec.host["entry_points"].items()):
        base = pascal(fn_short(fn))
        req = T.root(base + "Request", entry["request_schema"], "request")
        resp = T.root(base + "Response", entry["response_schema"], "response")
        outlive = entry.get("callbacks_outlive_call")
        cancelable = any(q.cls == "token" for q in twins.get(fn, []))
        entries[fn] = {"req": req, "resp": resp, "until": outlive["until"] if outlive else None, "dispatch": entry.get("dispatch"),
                       "callback": entry["callback"], "base": base, "request_schema": entry["request_schema"], "cancelable": cancelable}
    return entries


# Completion entry points whose public Java methods take a table of HostHandler by handler name (the same shape in every SDK).
HOST_TABLE_ENTRIES = {"transactionalSideEffectRun", "workflowCallbackStepRun", "workflowGraphRun", "workflowSequenceRun"}


def gen_entries(spec, hc):
    """Ops methods of the completion entry points: the request goes to Rust as JSON; handlers serve its requests by name."""
    M = []
    for ret, name, plist in completion_entries(spec):
        typed_by = TYPED_BY.get(name, name.removesuffix("_completion"))
        info = hc.get(typed_by)
        m = camel(fn_short(typed_by))
        rtype = info["resp"] if info else "JsonNode"
        token = any(q.cls == "token" for q in plist)
        mask = any(q.cls == "u32" and q.name == "handlers" for q in plist)
        retained = bool(info and info["until"])
        if [q.cls for q in plist if q.cls in ("string", "user")] != ["string", "user"]:
            raise SystemExit(f"{name}: expected one request string and a user pointer")
        params = [f"{info['req']} req" if info else "Object req", "Map<String, Callbacks.Handler> handlers"]
        params += (["int handlerMask"] if mask else []) + (["Cancellation cancellation"] if token else [])
        args = ["payload", "session"] + (["token"] if token else [])
        args += ["handlerMask" if q.name == "handlers" else "0" for q in plist if q.cls in ("u32", "u64")]
        native = f"(session, token) -> kernel.lib.{camel(fn_short(name))}({', '.join(args)})"
        wrap = (lambda e: f"decode({e}, {rtype}.class)") if info else (lambda e: e)
        doc = (f"Calls {name}: the request goes to Rust as JSON, handlers serve its requests by name (\"*\": any other name), each "
               "with the Cancellation of its own request.")
        if token:
            doc += " Cancelling cancellation (may be null) cancels the call in Rust."
        if retained:
            doc += " The handlers stay registered until Rust's closed notice."
        # Retained-handle entry points (asyncJobsOpenFleet, httpServerOpen, persistenceOpenConnector) and the
        # agent run entry point are internal plumbing; callWithHandlers has a public HostHandler overload below.
        vis = "" if (mask or retained or name == "ish_ffi_call_with_completion_handlers") else "public "
        hosted = vis == "public " and m in HOST_TABLE_ENTRIES  # public: a HostHandler table; the raw Callbacks.Handler form is `<m>Raw`
        mname = m + "Raw" if hosted else m
        if hosted:
            vis = ""
            pub = [params[0], "HostHandlers handlers"] + params[2:]
            pcall = ", ".join([params[0].split()[-1], "hostTool(handlers == null ? Map.of() : Map.copyOf(handlers.table()))"] + [q.split()[-1] for q in params[2:]])
            M += [javadoc(doc.replace('handlers serve its requests by name (\"*\": any other name), each with the Cancellation of its own request.',
                                      "handlers serve its requests by handler name."), "  "),
                  f"  public {rtype} {m}({', '.join(pub)}) {{", f"    return {mname}({pcall});", "  }", ""]
        M += [javadoc(doc, "  "), f"  {vis}{rtype} {mname}({', '.join(params)}) {{", "    byte[] payload = IshJson.bytes(req);"]
        if retained:
            M += [f"    Kernel.Outcome outcome = kernel.session(handlers, null, true, {native});", "    try {",
                  f"      return {wrap('finish(outcome)')};", "    } catch (RuntimeException error) {", "      outcome.release().run();",
                  "      throw error;", "    }", "  }", ""]
        else:
            cancel = "cancellation" if token else "null"
            M += [f"    return {wrap(f'finish(kernel.session(handlers, {cancel}, false, {native}))')};", "  }", ""]
        if token and not mask and name != "ish_ffi_call_with_completion_handlers":
            if hosted:
                params = [params[0], "HostHandlers handlers"] + params[2:]
            short = params[:-1]
            M += [javadoc(f"{m} without a cancellation.", "  "), f"  public {rtype} {m}({', '.join(short)}) {{",
                  f"    return {m}({', '.join(p.split()[-1] for p in short)}, null);", "  }", ""]
            M += java_forms.async_twins(m, rtype, params)
        if name == "ish_ffi_call_with_completion_handlers":
            M += [
                javadoc("Runs any operation that dispatches to host handlers (ish_ffi_call_with_completion_handlers): payload is the operation's request, handlers serves the handler names Rust dispatches to.", "  "),
                "  public JsonNode callWithHandlers(String operation, Object payload, HostHandlers handlers) {",
                "    return callWithHandlers(operation, payload, handlers, null);",
                "  }", "",
                javadoc("callWithHandlers with a cancellation token: cancelling it cancels the call in Rust.", "  "),
                "  public JsonNode callWithHandlers(String operation, Object payload, HostHandlers handlers, Cancellation cancellation) {",
                "    return callHostOp(operation, payload == null ? Map.of() : payload, handlers, cancellation, JsonNode.class);",
                "  }", "",
            ] + java_forms.async_twins("callWithHandlers", "JsonNode", ["String operation", "Object payload", "HostHandlers handlers", "Cancellation cancellation"])
    return M


# --------------------------------------------------------------------------------------
# Workflow graph builder, Condition constructors, step dispatch, storage connector
# --------------------------------------------------------------------------------------


def param_type(T, schema, hint):
    """Java type of a connector or constructor parameter: integers with minimum 0 are BigInteger (revisions, limits)."""
    t = schema.get("type")
    ts = [t] if isinstance(t, str) else list(t or [])
    kind = next((x for x in ts if x != "null"), None)
    if kind == "integer" and schema.get("minimum") == 0:
        return "java.math.BigInteger"
    if kind == "object":
        return "JsonNode"
    return T.java_type(schema, hint)[0]


def gen_unions(T):
    """Opaque type per `oneOf` definition plus one static constructor per closed variant. The constructors are the only
    way to build a value, so an invalid variant (unknown operator, mixed members) cannot be expressed."""
    out = []
    for cname, (defname, definition, defs) in sorted(T.unions.items()):
        T.defs = defs
        L = [javadoc(f"One of the closed variants of the Rust schema definition {defname!r}. Build it with the static constructors; Rust validates and evaluates it."),
             f"public final class {cname} {{", "  private final Object value;", "", f"  private {cname}(Object value) {{", "    this.value = value;", "  }", "",
             "  /** The JSON-encodable value. */", "  @JsonValue", "  public Object value() {", "    return value;", "  }", "",
             "  /** Wraps JSON read from Rust. */", "  @JsonCreator(mode = JsonCreator.Mode.DELEGATING)", f"  static {cname} fromJson(Object value) {{",
             f"    return new {cname}(value);", "  }"]
        for branch in definition["oneOf"]:
            ref = branch["$ref"].removeprefix("#/$defs/")
            variant = defs[ref]
            props, required = variant["properties"], variant.get("required", [])
            disc = next((p for p in props if p in required and isinstance(props[p].get("enum"), list)), None)
            if disc:
                names = [(ident(v), {disc: v}) for v in props[disc]["enum"]]
                params = [p for p in props if p != disc]
            else:
                if len(required) != 1:
                    raise SystemExit(f"{ref}: a union variant without a discriminator needs exactly one required member")
                names = [(ident(required[0]), {})]
                params = list(props)
            sig, body, optional = [], [], []  # sig rows: (declaration, argument name, optional)
            for p in params:
                ps = props[p]
                if ps.get("type") == "array":
                    sig.append((f"{T.java_type(ps['items'], cname + pascal(p))[0]}... items", "items", False))
                    body.append((p, "List.of(items)"))
                elif p in required:
                    sig.append((f"{param_type(T, ps, cname + pascal(p))} {ident(p)}", ident(p), False))
                    body.append((p, ident(p)))
                else:
                    sig.append((f"{param_type(T, ps, cname + pascal(p))} {ident(p)}", ident(p), True))
                    optional.append(p)
            sig.sort(key=lambda row: "..." in row[0])  # varargs last
            for vname, fixed in names:
                if vname in (cname, "value", "fromJson"):
                    vname += "Of"
                pairs = [(k, lit(v)) for k, v in fixed.items()] + body
                what = f"Builds the {ref} variant" + (f" ({disc}={json.dumps(next(iter(fixed.values())))})" if fixed else "") + "."
                L += ["", javadoc(what, "  "), f"  public static {cname} {vname}({', '.join(d for d, _, _ in sig)}) {{",
                      "    Map<String, Object> members = new LinkedHashMap<>();"]
                L += [f"    members.put({json.dumps(k)}, {v});" for k, v in pairs]
                L += [f"    if ({ident(p)} != null) members.put({json.dumps(p)}, {ident(p)});" for p in optional]
                L += [f"    return new {cname}(members);", "  }"]
                if optional:
                    L += ["", javadoc(what + " Optional members are left unset.", "  "),
                          f"  public static {cname} {vname}({', '.join(d for d, _, o in sig if not o)}) {{",
                          f"    return {vname}({', '.join('null' if o else n for _, n, o in sig)});", "  }"]
        L.append("}")
        T.add_file(cname, L, ("java.math.BigInteger",))
        out.append(cname)
    return out


def gen_graph_builder(T, entry):
    """Fluent builder for the workflow graph, derived from the properties of the graph definition: a scalar becomes a setter,
    an array of objects an Add<item>, a map of arrays an appending Add<item>, a map of other values a Set<item>. Node helpers
    come from the node's `kind` enum."""
    T.defs = entry["request_schema"]["$defs"]
    graph_ref = entry["request_schema"]["properties"]["graph"]["$ref"]
    graph = T.defs[graph_ref.removeprefix("#/$defs/")]
    gtype = T.ref_type(graph_ref)[0]
    builder = T.unique(gtype + "Builder")
    fields, methods, build = [], [], []
    node_ref = None
    for prop, ps in graph["properties"].items():
        cprop, ct, _, is_req = T.fields[gtype][prop]
        optional = not is_req
        t = ps.get("type")
        var = "_" + camel(prop)
        if t == "array" and "$ref" in ps.get("items", {}):
            item = singular(prop)
            node_ref = node_ref or (ps["items"]["$ref"] if prop == "nodes" else None)
            itype = T.ref_type(ps["items"]["$ref"])[0]
            fields.append(f"  private final List<{itype}> {var} = new ArrayList<>();")
            methods += [javadoc(f"Appends to {prop}.", "  "), f"  public {builder} add{pascal(item)}({itype} {ident(item)}) {{",
                        f"    {var}.add({ident(item)});", "    return this;", "  }", ""]
            build.append(f"{cprop}(" + (f"{var}.isEmpty() ? null : " if optional else "") + f"List.copyOf({var}))")
        elif t == "object" and isinstance(ps.get("additionalProperties"), dict):
            item = singular(prop)
            value = ps["additionalProperties"]
            elem = ct[len("Map<String, "):-1]
            if value.get("type") == "array":
                inner = elem[len("List<"):-1]
                fields.append(f"  private final Map<String, List<{inner}>> {var} = new LinkedHashMap<>();")
                methods += [javadoc(f"Appends targets to {prop}[key].", "  "), f"  @SafeVarargs", f"  public final {builder} add{pascal(item)}(String key, {inner}... values) {{",
                            f"    {var}.computeIfAbsent(key, k -> new ArrayList<>()).addAll(List.of(values));", "    return this;", "  }", ""]
                build.append(f"{cprop}(" + (f"{var}.isEmpty() ? null : " if optional else "") + f"new LinkedHashMap<>({var}))")
            else:
                fields.append(f"  private final Map<String, {elem}> {var} = new LinkedHashMap<>();")
                methods += [javadoc(f"Sets {prop}[key].", "  "), f"  public {builder} set{pascal(item)}(String key, {elem} value) {{",
                            f"    {var}.put(key, value);", "    return this;", "  }", ""]
                build.append(f"{cprop}(" + (f"{var}.isEmpty() ? null : " if optional else "") + f"new LinkedHashMap<>({var}))")
        else:
            fields.append(f"  private {ct} {var};")
            methods += [javadoc(f"Sets {prop}.", "  "), f"  public {builder} {ident(prop)}({ct} value) {{", f"    {var} = value;", "    return this;", "  }", ""]
            build.append(f'{cprop}({var} == null ? "" : {var})' if not optional and ct == "String" else f"{cprop}({var})")
    L = [javadoc(f"Assembles a {gtype}. Every method only records data; Rust validates, routes and runs the graph."),
         f"public final class {builder} {{"] + fields + ["", "  /** An empty graph definition. */", f"  public {builder}() {{}}", ""] + methods
    L += [javadoc("Returns the assembled graph.", "  "), f"  public {gtype} build() {{", f"    return {gtype}.builder()"]
    L += [f"        .{line}" for line in build] + ["        .build();", "  }"]
    if node_ref:
        node = T.defs[node_ref.removeprefix("#/$defs/")]
        ntype = T.ref_type(node_ref)[0]
        props, required = node["properties"], node.get("required", [])
        kind_prop = next(p for p, ps in props.items() if isinstance(ps.get("enum"), list))
        kind_field, kind_type, _, _ = T.fields[ntype][kind_prop]
        req_params = [p for p in required if p != kind_prop]
        for value in props[kind_prop]["enum"]:
            member = T.enum_members[kind_type][value]
            init = "".join(f".{T.fields[ntype][p][0]}({ident(p)})" for p in req_params) + f".{kind_field}({kind_type}.{member})"
            L += ["", javadoc(f"Appends a {value} node (addNode sets its optional members).", "  "),
                  f"  public {builder} add{pascal(value)}({', '.join(f'String {ident(p)}' for p in req_params)}) {{",
                  f"    return addNode({ntype}.builder(){init}.build());", "  }"]
    L += ["}"]
    T.add_file(builder, L)
    T.add_file("WorkflowStepOptions", [
        javadoc("Options of a workflow step node (Rust's WorkflowStepOptions); a null option is not sent.", params=[
            ("maxVisits", "how often Rust may visit the node"), ("requiresApproval", "whether the step waits for approval"),
            ("compensate", "the node whose handler compensates this step"), ("outputKey", "the state key that receives the step result")]),
        "public record WorkflowStepOptions(Long maxVisits, Boolean requiresApproval, String compensate, String outputKey) {",
        "  /** A builder with every option unset. */", "  public static Builder builder() {", "    return new Builder();", "  }", "",
        "  /** Builds WorkflowStepOptions. */", "  public static final class Builder {",
        "    private Long maxVisits;", "    private Boolean requiresApproval;", "    private String compensate;", "    private String outputKey;", "",
        "    private Builder() {}", "",
        "    /** How often Rust may visit the node. */", "    public Builder maxVisits(Long value) {", "      maxVisits = value;", "      return this;", "    }", "",
        "    /** Whether the step waits for approval. */", "    public Builder requiresApproval(Boolean value) {", "      requiresApproval = value;", "      return this;", "    }", "",
        "    /** The node whose handler compensates this step. */", "    public Builder compensate(String value) {", "      compensate = value;", "      return this;", "    }", "",
        "    /** The state key that receives the step result. */", "    public Builder outputKey(String value) {", "      outputKey = value;", "      return this;", "    }", "",
        "    /** The options. */", "    public WorkflowStepOptions build() {", "      return new WorkflowStepOptions(maxVisits, requiresApproval, compensate, outputKey);", "    }",
        "  }", "}"])
    return builder


def gen_host_entries(T, hc):
    """Step dispatch for the entry points whose callback is dispatched by name (Ops method lines)."""
    graph = hc["ish_ffi_workflow_graph_run"]
    step = hc["ish_ffi_workflow_callback_step_run"]
    d = graph["dispatch"]
    field = T.fields[graph["req"]][d["registered_field"]][0]
    missing = d["missing_handler_error"].replace("<name>", '" + name + "')
    T.add_file("StepHandler", [javadoc("Serves workflow steps. name is the handler name Rust asked for; input is the step input. The result is JSON-encoded."),
                               "@FunctionalInterface", "public interface StepHandler {", "  Object handle(String name, com.fasterxml.jackson.databind.JsonNode input) throws Exception;", "",
                               "  /** A step handler that completes asynchronously (the old SDK's CompletionStage form). */", "  @FunctionalInterface", "  interface Async {",
                               "    java.util.concurrent.CompletionStage<?> handle(String name, com.fasterxml.jackson.databind.JsonNode input) throws Exception;", "  }", "",
                               "  /** Adapts an asynchronous handler: the handler thread waits for the stage. A failed stage",
                               "   * is the handler's failure, with its cause unwrapped. */", "  static StepHandler async(Async handler) {",
                               '    IshClient.AgentRules.required("handler", handler);', "    return (name, input) -> {", "      try {",
                               "        return handler.handle(name, input).toCompletableFuture().get();", "      } catch (java.util.concurrent.ExecutionException failure) {",
                               "        Throwable cause = failure.getCause();", "        if (cause instanceof Exception exception) throw exception;", "        throw failure;", "      }", "    };", "  }", "}"])
    return [
        "  // Serves step requests from handlers (by handler name), falling back to fallback.",
        "  private static Map<String, Callbacks.Handler> steps(Map<String, StepHandler> handlers, StepHandler fallback) {",
        "    return Map.of(\"*\", (name, args, cancellation) -> {",
        "      StepHandler handler = handlers != null && handlers.containsKey(name) ? handlers.get(name) : fallback;",
        f'      if (handler == null) throw new IllegalStateException("{missing}");',
        "      return IshJson.text(handler.handle(name, IshJson.parse(args)));", "    });", "  }", "",
        javadoc(f"Runs a graph and serves its steps from handlers (by handler name) and fallback. Without a fallback the handler names are sent as "
                f"{d['registered_field']!r} unless req already sets them, so Rust fails before running a step nobody can serve. Steps of fan-out nodes "
                "run concurrently; handlers must be thread-safe.", "  "),
        f"  public {graph['resp']} workflowGraphRunHandlers({graph['req']} req, Map<String, StepHandler> handlers, StepHandler fallback, Cancellation cancellation) {{",
        f"    if (fallback == null && req.{field}() == null)",
        f"      req = req.toBuilder().{field}(handlers == null ? List.of() : List.copyOf(handlers.keySet())).build();",
        f"    return {camel(graph['base'])}Raw(req, steps(handlers, fallback), cancellation);", "  }", "",
        javadoc("workflowGraphRunHandlers without a cancellation. Cancelling the cancellation of the four-argument form stops the run in Rust before its next step.", "  "),
        f"  public {graph['resp']} workflowGraphRunHandlers({graph['req']} req, Map<String, StepHandler> handlers, StepHandler fallback) {{",
        "    return workflowGraphRunHandlers(req, handlers, fallback, null);", "  }", "",
        javadoc("Runs a graph and serves its steps from handlers.", "  "),
        f"  public {graph['resp']} workflowGraphRunHandlers({graph['req']} req, Map<String, StepHandler> handlers) {{",
        "    return workflowGraphRunHandlers(req, handlers, null);", "  }", "",
        javadoc("Runs one durable callback step; execute receives the step input.", "  "),
        f"  public {step['resp']} workflowCallbackStepRunHandler({step['req']} req, Callbacks.JsonHandler execute, Cancellation cancellation) {{",
        f"    return {camel(step['base'])}Raw(req, Map.of(\"*\", IshJson.handler(execute)), cancellation);", "  }", "",
        javadoc("workflowCallbackStepRunHandler without a cancellation.", "  "),
        f"  public {step['resp']} workflowCallbackStepRunHandler({step['req']} req, Callbacks.JsonHandler execute) {{",
        "    return workflowCallbackStepRunHandler(req, execute, null);", "  }", ""] + java_forms.async_twins(
        "workflowGraphRunHandlers", graph["resp"], [f"{graph['req']} req", "Map<String, StepHandler> handlers", "StepHandler fallback", "Cancellation cancellation"]) + [
        javadoc("workflowGraphRunHandlersAsync without a fallback.", "  "),
        f"  public java.util.concurrent.CompletableFuture<{graph['resp']}> workflowGraphRunHandlersAsync({graph['req']} req, Map<String, StepHandler> handlers) {{",
        "    return workflowGraphRunHandlersAsync(req, handlers, null);", "  }", ""] + java_forms.async_twins(
        "workflowCallbackStepRunHandler", step["resp"], [f"{step['req']} req", "Callbacks.JsonHandler execute", "Cancellation cancellation"]) + [
        javadoc("Runs one durable callback step; execute (asynchronous) receives the step input and answers a stage.", "  "),
        f"  public {step['resp']} workflowCallbackStepRunHandler({step['req']} req, Callbacks.AsyncJsonHandler execute, Cancellation cancellation) {{",
        f"    return {camel(step['base'])}Raw(req, Map.of(\"*\", IshJson.handler(execute::handle)), cancellation);", "  }", "",
        javadoc("workflowCallbackStepRunHandler (asynchronous execute) without a cancellation.", "  "),
        f"  public {step['resp']} workflowCallbackStepRunHandler({step['req']} req, Callbacks.AsyncJsonHandler execute) {{",
        "    return workflowCallbackStepRunHandler(req, execute, null);", "  }", ""] + java_forms.async_twins(
        "workflowCallbackStepRunHandler", step["resp"], [f"{step['req']} req", "Callbacks.AsyncJsonHandler execute", "Cancellation cancellation"]) + [
        javadoc("Runs a workflow sequence and serves its steps from handlers (by handler id) and fallback; a step receives the current state and returns the next. Cancelling the cancellation stops the run in Rust.", "  "),
        "  public JsonNode workflowSequenceRunHandlers(Object req, Map<String, StepHandler> handlers, StepHandler fallback, Cancellation cancellation) {",
        "    return workflowSequenceRunRaw(req, steps(handlers, fallback), cancellation);", "  }", "",
        javadoc("workflowSequenceRunHandlers without a cancellation.", "  "),
        "  public JsonNode workflowSequenceRunHandlers(Object req, Map<String, StepHandler> handlers, StepHandler fallback) {",
        "    return workflowSequenceRunHandlers(req, handlers, fallback, null);", "  }", "",
        javadoc("Runs a workflow sequence and serves its steps from handlers.", "  "),
        "  public JsonNode workflowSequenceRunHandlers(Object req, Map<String, StepHandler> handlers) {",
        "    return workflowSequenceRunHandlers(req, handlers, null);", "  }", ""] + java_forms.async_twins(
        "workflowSequenceRunHandlers", "JsonNode", ["Object req", "Map<String, StepHandler> handlers", "StepHandler fallback", "Cancellation cancellation"]) + [
        javadoc("workflowSequenceRunHandlersAsync without a fallback.", "  "),
        "  public java.util.concurrent.CompletableFuture<JsonNode> workflowSequenceRunHandlersAsync(Object req, Map<String, StepHandler> handlers) {",
        "    return workflowSequenceRunHandlersAsync(req, handlers, null);", "  }", ""]


STORAGE_RESULTS = {"record_or_null": "JsonNode", "record_or_nil": "JsonNode", "ack": "void", "bool": "boolean", "records": "List<JsonNode>"}
STORAGE_EXTRACT = {"String": 'str(request, "{}")', "JsonNode": 'value(request, "{}")', "java.math.BigInteger": 'unsigned(request, "{}")',
                   "boolean": 'flag(request, "{}")'}
STORAGE_HELPERS = """\
  private static JsonNode value(JsonNode request, String name) {
    return request != null && request.isObject() && request.has(name) ? request.get(name) : com.fasterxml.jackson.databind.node.MissingNode.getInstance();
  }

  private static String optStr(JsonNode request, String name) {
    JsonNode value = value(request, name);
    return value.isTextual() ? value.textValue() : null;
  }

  private static String str(JsonNode request, String name) {
    String value = optStr(request, name);
    return value == null ? "" : value;
  }

  private static <T> List<T> orEmpty(List<T> list) {
    return list == null ? List.of() : list;
  }

  private static boolean flag(JsonNode request, String name) {
    return value(request, name).isBoolean() && value(request, name).booleanValue();
  }

  private static java.math.BigInteger unsigned(JsonNode request, String name) {
    JsonNode value = value(request, name);
    return value.isIntegralNumber() ? value.bigIntegerValue() : null;
  }
"""


STORAGE_REQUEST = "__ish_storage"
COMPLETION_TWIN = "ish_ffi_persistence_open_connector_completion"


def gen_storage(T, spec, hc):
    """Returns Ops method lines; writes the connector interfaces."""
    storage = spec.host["callbacks"]["storage"]
    defs = storage["request_schema"]["$defs"]
    branch = {}
    for ref in storage["request_schema"]["oneOf"]:
        d = defs[ref["$ref"].removeprefix("#/$defs/")]
        branch[d["properties"]["op"]["const"]] = d["properties"]
    rows, optional = [], []
    for op, row in storage["dispatch"].items():
        types = [param_type(T, branch[op][a], "Storage" + pascal(a)) for a in row["args"]]
        types = ["boolean" if a == "descending" else t for a, t in zip(row["args"], types)]
        # optional ops (query pushdown) are served by StorageQuerier, a capability a connector may add
        (optional if row.get("optional") else rows).append((op, row, types))

    def signature(row, types):
        params = ", ".join(f"{t} {ident(a)}" for a, t in zip(row["args"], types))
        return f"  {STORAGE_RESULTS[row['result']]} {camel(row['method'])}({params}) throws Exception;"

    L = [javadoc("The host side of a Rust persistence handle opened in scan mode: flat JSON records addressed by collection and key. "
                 "putIf must be an atomic compare-and-swap on the record's integer \"revision\". Rust applies filters, ordering and limits "
                 "to what scan returns."), "public interface StorageConnector {"]
    L += [signature(row, types) for _, row, types in rows] + ["}"]
    T.add_file("StorageConnector", L, ("com.fasterxml.jackson.databind.JsonNode",))
    # the dispatch row's method name (limit is an unsigned 64-bit value)
    querier = {op: (camel(row["method"]), row, types) for op, row, types in optional}
    L = [javadoc("Optional query pushdown for an StorageConnector. A connector that also implements this interface is opened without "
                 "scan mode: Rust sends filters (dotted field path to expected value, all must match), ordering and limit to query "
                 "instead of scanning the whole collection. Results must equal what Rust computes from scan."),
         "public interface StorageQuerier {"]
    for name, row, types in querier.values():
        params = ", ".join(f"{t} {ident(a)}" for a, t in zip(row["args"], types))
        L.append(f"  {STORAGE_RESULTS[row['result']]} {name}({params}) throws Exception;")
    T.add_file("StorageQuerier", L + ["}"], ("com.fasterxml.jackson.databind.JsonNode",))
    adapter = storage["workflow_adapter_methods"]
    L = [javadoc('Serves durable workflow step persistence (requests with op "workflow_adapter"); it supplies storage, never policy.'),
         "public interface WorkflowStepStore {"]
    L += [f"  {STORAGE_RESULTS[row['result']]} {camel(row['method'])}(JsonNode request) throws Exception;" for row in adapter.values()] + ["}"]
    T.add_file("WorkflowStepStore", L, ("com.fasterxml.jackson.databind.JsonNode",))
    # The asynchronous forms of the three storage interfaces: the same methods returning a CompletionStage of the result
    # (awaited on Rust's callback thread, see IshClient.awaitStage), opened with the same openStorageConnector /
    # openWorkflowStepStore names.
    box = {"void": "Void", "boolean": "Boolean"}
    stage = lambda r: f"CompletionStage<{box.get(STORAGE_RESULTS[r], STORAGE_RESULTS[r])}>"  # noqa: E731
    sig = lambda name, row, types: f"{name}({', '.join(f'{t} {ident(a)}' for a, t in zip(row['args'], types))})"  # noqa: E731
    stage_imports = ("com.fasterxml.jackson.databind.JsonNode", "java.util.concurrent.CompletionStage")
    T.add_file("AsyncStorageConnector", [javadoc("StorageConnector whose methods complete asynchronously."), "public interface AsyncStorageConnector {"]
               + [f"  {stage(row['result'])} {sig(camel(row['method']) + 'Async', row, types)} throws Exception;" for _, row, types in rows] + ["}"], stage_imports)
    T.add_file("AsyncStorageQuerier", [javadoc("StorageQuerier for an AsyncStorageConnector: query completes asynchronously."), "public interface AsyncStorageQuerier {"]
               + [f"  {stage(row['result'])} {sig(name + 'Async', row, types)} throws Exception;" for name, row, types in querier.values()] + ["}"], stage_imports)
    T.add_file("AsyncWorkflowStepStore", [javadoc("WorkflowStepStore whose methods complete asynchronously."), "public interface AsyncWorkflowStepStore {"]
               + [f"  {stage(row['result'])} {camel(row['method'])}Async(JsonNode request) throws Exception;" for row in adapter.values()] + ["}"], stage_imports)

    def answer(result, call, pad):
        if result == "ack":
            return [f"{pad}{call};", f"{pad}return null;"]
        if result == "records":
            return [f"{pad}return orEmpty({call});"]
        return [f"{pad}return {call};"]

    entry = hc["ish_ffi_persistence_open_connector"]
    req, base = entry["req"], entry["base"]
    if f'("{STORAGE_REQUEST}", request_json)' not in spec.header_text:
        raise SystemExit(f"ish.h no longer sends storage requests as {STORAGE_REQUEST!r}")
    scan = T.fields[req]["scan_mode"][0]
    cquery, cscan = T.fields[req]["connector_query"][0], T.fields[req]["connector_scan"][0]
    adapter_flag = T.fields[req]["workflow_adapter"][0]
    M = ["  // Dispatches Rust's storage requests to a connector or a workflow step store.",
         "  private static Callbacks.JsonHandler storageHandler(StorageConnector connector, WorkflowStepStore steps) {", "    return request -> {",
         '      switch (str(request, "op")) {']
    for op, row, types in rows:
        args = ", ".join(STORAGE_EXTRACT[t].format(a) for a, t in zip(row["args"], types))
        M.append(f"        case {json.dumps(op)}: {{")
        M += answer(row["result"], f"connector.{camel(row['method'])}({args})", "          ")
        M.append("        }")
    for op, (name, row, types) in querier.items():
        nullable = lambda a, t: t == "String" and "null" in (branch[op][a].get("type") or [])  # noqa: E731
        args = ", ".join(('optStr(request, "{}")' if nullable(a, t) else STORAGE_EXTRACT[t]).format(a) for a, t in zip(row["args"], types))
        M += [f"        case {json.dumps(op)}: {{",
              f'          if (!(connector instanceof StorageQuerier querier)) throw new IllegalStateException("the connector does not implement StorageQuerier");']
        M += answer(row["result"], f"querier.{name}({args})", "          ")
        M.append("        }")
    M += ['        case "workflow_adapter": {', '          if (steps == null) throw new IllegalStateException("no WorkflowStepStore is registered for this handle");',
          '          JsonNode arguments = value(request, "arguments");', '          switch (str(request, "method")) {']
    for method, row in adapter.items():
        M.append(f"            case {json.dumps(method)}: {{")
        M += answer(row["result"], f"steps.{camel(row['method'])}(arguments)", "              ")
        M.append("            }")
    M += ["            default:", "              break;", "          }",
          '          throw new IllegalStateException("unknown workflow persistence callback \'" + str(request, "method") + "\'");', "        }",
          "        default:", "          break;", "      }",
          '      throw new IllegalStateException("unknown storage connector operation \'" + str(request, "op") + "\'");', "    };", "  }", ""]
    M += STORAGE_HELPERS.splitlines() + [
        "", f"  // The request name of every storage request (ish.h, {COMPLETION_TWIN}).", f'  private static final String STORAGE_REQUEST = "{STORAGE_REQUEST}";', "",
        javadoc(f"Opens a Rust persistence handle backed by a host connector ({COMPLETION_TWIN}). A connector that also "
                "implements StorageQuerier is opened with query pushdown (Rust sends filters, ordering and limit to query) unless req sets "
                f"{scan} to true; any other connector is opened in scan mode and Rust applies filters, ordering and limits to what scan returns. "
                "Closing the returned store releases the connector.", "  "),
        f"  public PersistenceStore openStorageConnector({req} req, StorageConnector connector) {{",
        "    return openStorageConnector(req, connector, connector instanceof StorageQuerier);",
        "  }", "",
        "  // The methods the connector implements are host facts; Rust decides between pushdown and scan mode.",
        f"  private PersistenceStore openStorageConnector({req} req, StorageConnector connector, boolean query) {{",
        f"    return PersistenceStore.fromHandle(this, {camel(base)}(req.toBuilder().{cquery}(query).{cscan}(connector != null).build(), Map.of(STORAGE_REQUEST, IshJson.handler(storageHandler(connector, null)))).handle());",
        "  }", "",
        javadoc("Opens a host connector with default options; see openStorageConnector(req, connector).", "  "),
        "  public PersistenceStore openStorageConnector(StorageConnector connector) {",
        f"    return openStorageConnector({req}.builder().build(), connector);",
        "  }", "",
        javadoc("openStorageConnector with an asynchronous connector (query pushdown when it also implements AsyncStorageQuerier); "
                "a stage still pending when Rust calls from a blocking call fails with async_handler_in_sync_call.", "  "),
        f"  public PersistenceStore openStorageConnector({req} req, AsyncStorageConnector connector) {{",
        f"    return openStorageConnector(req, connector == null ? null : new AsyncStorage(connector, null), connector instanceof AsyncStorageQuerier);",
        "  }", "",
        javadoc("Opens an asynchronous host connector with default options.", "  "),
        "  public PersistenceStore openStorageConnector(AsyncStorageConnector connector) {",
        f"    return openStorageConnector({req}.builder().build(), connector);",
        "  }", "",
        javadoc("openWorkflowStepStore with an asynchronous step store.", "  "),
        "  public PersistenceStore openWorkflowStepStore(AsyncWorkflowStepStore steps) {",
        "    return openWorkflowStepStore((WorkflowStepStore) new AsyncStorage(null, IshClient.AgentRules.required(\"steps\", steps)));",
        "  }", "",
        "  // The blocking view of an asynchronous connector or step store: each call awaits its stage (IshClient.awaitStage).",
        "  private record AsyncStorage(AsyncStorageConnector connector, AsyncWorkflowStepStore steps) implements StorageConnector, StorageQuerier, WorkflowStepStore {",
        "    @SuppressWarnings(\"unchecked\")",
        "    private static <R> R await(java.util.concurrent.CompletionStage<R> stage) throws Exception {",
        "      return (R) IshClient.awaitStage(stage, null);",
        "    }",
        ""]
    def forward(name, row, types):
        call = f"await(connector.{name}Async({', '.join(ident(a) for a in row['args'])}))"
        result = STORAGE_RESULTS[row["result"]]
        return [f"    @Override public {result} {sig(name, row, types)} throws Exception {{ {call if result == 'void' else 'return ' + call}; }}"]
    for _, row, types in rows:
        M += forward(camel(row["method"]), row, types)
    for name, row, types in querier.values():
        params = sig(name, row, types)
        M += [f"    @Override public {STORAGE_RESULTS[row['result']]} {params} throws Exception {{",
              '      if (!(connector instanceof AsyncStorageQuerier querier)) throw new IllegalStateException("the connector does not implement StorageQuerier");',
              f"      return await(querier.{name}Async({', '.join(ident(a) for a in row['args'])}));", "    }"]
    for row in adapter.values():
        result = STORAGE_RESULTS[row["result"]]
        call = f"await(steps.{camel(row['method'])}Async(request))"
        M.append(f"    @Override public {result} {camel(row['method'])}(JsonNode request) throws Exception {{ {call if result == 'void' else 'return ' + call}; }}")
    M += ["  }", "",
        javadoc("Registers an WorkflowStepStore as a handle for the durable callback step.", "  "),
        "  public PersistenceStore openWorkflowStepStore(WorkflowStepStore steps) {", "    IshClient.AgentRules.required(\"steps\", steps);",
        f"    return PersistenceStore.fromHandle(this, {camel(base)}({req}.builder().{adapter_flag}(true).build(), Map.of(STORAGE_REQUEST, IshJson.handler(storageHandler(null, steps)))).handle());",
        "  }", ""]
    return M


# --------------------------------------------------------------------------------------
# Typed errors: one <Type>Exception per type of crates/ish-core/schemas/error-codes.json (Spec.error_types)
# --------------------------------------------------------------------------------------

DETAIL_GETTERS = {"string": ("String", "detailText"), "integer": ("Long", "detailLong"), "number": ("Double", "detailDouble"),
                  "boolean": ("Boolean", "detailBoolean")}


def detail_getter(schema):
    t = schema.get("type")
    kinds = [x for x in ([t] if isinstance(t, str) else list(t or [])) if x != "null"]
    return DETAIL_GETTERS.get(kinds[0], ("JsonNode", "detail")) if len(kinds) == 1 else ("JsonNode", "detail")


def detail_accessors(members, indent="  "):
    out = []
    for name, schema in members.items():
        jtype, getter = detail_getter(schema)
        doc = schema.get("description") or f"The details member {name!r}, or null when the envelope has none."
        # a detail named like a member of the error (its message) is the detail<Name> accessor in every SDK
        member = ident("detail_" + name) if name in ("message", "code", "details", "cause") else ident(name)
        out += ["", javadoc(doc, indent), f"{indent}public {jtype} {member}() {{", f'{indent}  return {getter}("{name}");', f"{indent}}}"]
    return out


def gen_errors(spec):
    """One <Type>Exception per canonical SurfaceSpec error type: the host-facing (message, details[, cause]) constructors
    (the code is the type's first catalogue code), the envelope constructor fromEnvelope uses, and typed accessors."""
    surface = spec.surface
    files, cases = {}, []
    for rec in surface.error_records:
        cls = rec.native_name("java")
        if cls in RESERVED_TYPES:
            raise SystemExit(f"typed error {cls} collides with a reserved Java name")
        cases.append(f"      case {', '.join(json.dumps(c) for c in rec.codes)} -> new {cls}(message, responseJson, code, details, cause);")
        codes = ", ".join(rec.codes)
        L = HEAD + ["import com.fasterxml.jackson.databind.JsonNode;", "",
                    javadoc(f"The failure of error code(s) {codes} (sdks/generator/surface/surface.json + crates/ish-core/schemas/error-codes.json). " + rec.description),
                    f"public final class {cls} extends IshException {{", "  private static final long serialVersionUID = 1L;", "",
                    javadoc(f"A host-raised failure with code {rec.codes[0]!r}: Rust reads the code and details from the failure "
                            "report of the callback that throws it.", "  "),
                    f"  public {cls}(String message, JsonNode details) {{", "    this(message, details, null);", "  }", "",
                    javadoc(f"A host-raised failure with code {rec.codes[0]!r} and a cause.", "  "),
                    f"  public {cls}(String message, JsonNode details, Throwable cause) {{",
                    f'    super(message, null, "{rec.codes[0]}", details, cause);', "  }", "",
                    "  /** The failure of an error envelope (see IshException.fromEnvelope). */",
                    f"  {cls}(String message, String responseJson, String code, JsonNode details, Throwable cause) {{",
                    "    super(message, responseJson, code, details, cause);", "  }"]
        L += detail_accessors(rec.details) + ["}"]
        files[f"{SRC}/{cls}.java"] = file_text(L)
    accessors = "\n".join(detail_accessors(surface.callback_details)) + "\n"
    text = EXCEPTION_JAVA.replace("{accessors}", accessors.replace("{", "{{").replace("}", "}}")).replace("{cases}", "\n".join(cases).replace("{", "{{").replace("}", "}}"))
    files[f"{SRC}/IshException.java"] = text.format(banner=BANNER, pkg=PKG)
    return files


def render(spec):
    files = {f"{SRC}/NativeLib.java": gen_native(spec), "pom.xml": POM}
    T = Types()
    methods, consts, typed = gen_ops(spec, T)
    handle_methods, taker_info = gen_handles(spec, typed, T)
    hc = host_entry_types(T, spec)
    host_persistence_request(T, spec)
    facade_index = gen_facades(spec, typed, T, hc)
    gen_functions(spec, typed, T)
    entry_methods = gen_entries(spec, hc)
    files[f"{SRC}/Callbacks.java"] = CALLBACKS.format(banner=BANNER, pkg=PKG)
    files[f"{SRC}/HostHandler.java"] = java_host.host_handler_file()
    files[f"{SRC}/HostHandlers.java"] = callbacks.java_host_handlers(BANNER, PKG)
    for model_name, model_text in callbacks.java_model_types(BANNER, PKG).items():
        files[f"{SRC}/{model_name}.java"] = model_text
    for sandbox_name, sandbox_text in sandboxes.java(spec, BANNER).items():
        files[f"{SRC}/{sandbox_name}"] = file_text(sandbox_text.splitlines())
    for item_name, item_text in module_items.java_files(BANNER).items():
        files[f"{SRC}/{item_name}"] = file_text(item_text.splitlines())
    for runner_name, runner_text in runner.java(spec, BANNER).items():
        files[f"{SRC}/{runner_name}"] = file_text(runner_text.splitlines())
    java_host.render(spec, T, typed, taker_info, T.add_file)
    files.update(java_host.render_templates(spec, SRC))
    gen_graph_builder(T, spec.host["entry_points"]["ish_ffi_workflow_graph_run"])
    step_methods = gen_host_entries(T, hc)
    storage_methods = gen_storage(T, spec, hc)
    gen_unions(T)  # unions first reached through the graph builder
    files[f"{SRC}/IshJson.java"] = (RUNTIME_JAVA.replace("{banner}", BANNER).replace("{pkg}", PKG)
                                    .replace("{json_max_depth}", str(spec.ops_doc["json_max_depth"])))
    files.update(gen_errors(spec))
    head = OPS_HEAD.format(banner=BANNER, pkg=PKG, close_op=HANDLE_CLOSE_OP, close_const=const_name(HANDLE_CLOSE_OP))
    files[f"{SRC}/Ops.java"] = head + "\n".join(methods + handle_methods + entry_methods + step_methods + storage_methods).rstrip("\n") + "\n}\n"
    names = HEAD + [javadoc("Operation names exposed by the Rust core ABI."), "final class OpNames {", "  private OpNames() {}", ""]
    names += [f'  public static final String {n} = "{o}";' for n, o in consts]
    names += ["", javadoc("Every Rust ABI operation.", "  "), "  public static final List<String> ALL = List.of("]
    names += [",\n".join(f"      {n}" for n, _ in consts), "  );", "}"]
    files[f"{SRC}/OpNames.java"] = file_text(HEAD + ["import java.util.List;", ""] + names[len(HEAD):])
    reg = HEAD + ["import java.util.*;", "", javadoc("The request and response type of every operation an SDK exposes (rust_internal operations have none)."), "public final class Registry {", "  private Registry() {}", "",
                  javadoc("Operation name to request record.", "  "), "  public static final Map<String, Class<?>> REQUEST_TYPES = Map.ofEntries("]
    reg += [",\n".join(f'      Map.entry("{op}", {rq}.class)' for op, (rq, _) in sorted(typed.items()) if op not in RUST_INTERNAL), "  );", "",
            javadoc("Operation name to response type (JsonNode when the schema is not a JSON object).", "  "),
            "  public static final Map<String, Class<?>> RESPONSE_TYPES = Map.ofEntries("]
    reg += [",\n".join(f'      Map.entry("{op}", {rs}.class)' for op, (_, rs) in sorted(typed.items()) if op not in RUST_INTERNAL), "  );", "}"]
    files[f"{SRC}/Registry.java"] = file_text(reg[:2] + ["import com.fasterxml.jackson.databind.JsonNode;"] + reg[2:])
    # last: emitting the entry points and the workflow file may add types
    files.update(render_agent(spec, T, typed, PKG, SRC, BANNER, const_name))
    files.update(T.files)
    merge_client(files)
    return files


def merge_client(files):
    """One client class: the generated operation methods (Ops.java) and every agent call form (AgentCalls.java) are members
    of IshClient, the only client type of the SDK (the other SDKs' IshClient); Ops and AgentCalls are not emitted."""
    ops, calls, client = files.pop(f"{SRC}/Ops.java"), files.pop(f"{SRC}/AgentCalls.java"), files[f"{SRC}/IshClient.java"]

    def body(text, header):
        start = text.index(header) + len(header)
        return text[start:text.rstrip().rindex("}")].strip("\n")

    def imports(text):
        return [line for line in text.splitlines() if line.startswith("import ")]

    ops_body = body(ops, "public final class Ops implements AutoCloseable {").replace("public Ops(", "public IshClient(").replace(
        "{@link #Ops()}", "{@link #IshClient()}")
    calls_body = body(calls, "public abstract class AgentCalls {")
    calls_body = re.sub(r"^  AgentCalls\(\) \{\}\n", "", calls_body, flags=re.M)
    calls_body = re.sub(r"\n  /\*\* The typed operation client\. \*/\n  public abstract Ops ops\(\);\n", "\n", calls_body)
    calls_body = re.sub(r"\n  abstract [^;]*;\n", "\n", calls_body)
    have = set(imports(client))
    extra = sorted({i for i in imports(ops) + imports(calls) if i not in have})
    first = client.index("import ")
    client = client[:first] + "".join(i + "\n" for i in extra) + client[first:]
    derived = lambda code: f"  // schema-derived:begin\n{code}\n  // schema-derived:end"
    files[f"{SRC}/IshClient.java"] = client.replace("@@CLIENT_FORMS@@", derived(calls_body)).replace("@@OPS_BODY@@", derived(ops_body))
    for name, text in list(files.items()):
        if name.endswith(".java"):
            files[name] = re.sub(r"\bOps\b", "IshClient", text)
