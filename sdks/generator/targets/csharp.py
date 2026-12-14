"""C# target: emits sdks/csharp from the shared spec (see sdks/generator/spec.py).

Outputs (never edited by hand):
  sdks/csharp/native/   P/Invoke layer: export table, one wrapper per ish.h entry point, one
                             [UnmanagedCallersOnly] trampoline per host-callback typedef       (from ish.h)
  sdks/csharp/ish/      typed records and enums, one method per operation (sync + Task), handle types,
                             facades, IshException, typed host-callback adapters, workflow builder (from the specs)
  sdks/csharp/Ish.Harness.csproj

Hand-written code lives only in sdks/csharp/kernel/.
"""

from __future__ import annotations

import json
import re

from spec import (RequestFields, surface_value_types, surface_constants, surface_functions, canonical_enum_names, canonical_struct_names, RUST_INTERNAL, BANNER, facade_field_note, CALLBACK_SEMANTICS, COMPLETION_MODE_ENTRY_POINTS, ENVELOPE_ERROR_FIELDS, HANDLE_CLOSE_OP, ROOT,
                  callback_kind, camel, fn_short, pascal, singular, split_param)

from targets import csharp_agent, csharp_fleet, csharp_host, module_items, native_library, runner, sandboxes, streams  # noqa: E402

NAME = "csharp"
OUT = ROOT / "sdks/csharp"
OWNED_DIRS = ("native", "ish")  # every file here must be generated
NS = "Ish.Harness"
HEAD = [BANNER, "#nullable enable", ""]

CS_WORDS = set("""abstract as base bool break byte case catch char checked class const continue decimal default delegate do double else
enum event explicit extern false finally fixed float for foreach goto if implicit in int interface internal is lock long namespace new
null object operator out override params private protected public readonly ref return sbyte sealed short sizeof stackalloc static
string struct switch this throw true try typeof uint ulong unchecked unsafe ushort using virtual void volatile while""".split())


def ident(name: str) -> str:
    name = camel(name)
    return "@" + name if name in CS_WORDS else name


def lit(value) -> str:
    """C# literal of a JSON scalar."""
    if isinstance(value, bool):
        return "true" if value else "false"
    return json.dumps(value)


def summary(text: str, indent: str = "") -> str:
    text = text.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
    return f"{indent}/// <summary>{text}</summary>"


# --------------------------------------------------------------------------------------
# native/ (P/Invoke) generation, from ish.h only
# --------------------------------------------------------------------------------------


def native_param_type(p) -> str:
    return {"string": "byte*", "owned": "byte*", "cb": "nint", "free": "nint", "user": "nint", "token": "nint", "notify": "nint",
            "u32": "uint", "u64": "ulong"}[p.cls]


# C types of the completion-mode entry points (spec.py leaves them out of spec.protos): ish.h's completion callback is the
# kernel's Notify trampoline; an entry point with any other callback parameter (a stream callback) is not bound.
COMPLETION_PARAM_CLASSES = {"const char *": "string", "ish_completion_callback": "notify", "void *": "user",
                            "const IshCancellationToken *": "token", "uint32_t": "u32", "uint64_t": "u64"}


def completion_protos(spec):
    """The completion-mode prototypes of ish.h (callback completion, token ids and the completion entry points), classified
    from their C types alone: (ret, name, params)."""
    text = re.sub(r"typedef[^;]*;", "", re.sub(r"/\*.*?\*/", "", spec.header_text, flags=re.S), flags=re.S)
    out = []
    for m in re.finditer(r"^\s*([A-Za-z_][\w\s\*]*?)\b(ish_ffi_\w+)\s*\((.*?)\)\s*;", text, flags=re.S | re.M):
        ret, name, params = " ".join(m.group(1).split()), m.group(2), m.group(3).strip()
        if name not in COMPLETION_MODE_ENTRY_POINTS:
            continue
        plist = [] if params in ("", "void") else [split_param(q, i) for i, q in enumerate(params.split(","))]
        for q in plist:
            q.cls = COMPLETION_PARAM_CLASSES.get(" ".join(q.ctype.split()), "")
        if all(q.cls for q in plist):
            out.append((ret, name, plist))
    return out


def native_ret_type(ret: str) -> str:
    if ret == "char *":
        return "byte*"
    if ret == "uint32_t":
        return "uint"
    if ret == "uint64_t":
        return "ulong"
    if ret == "int32_t":
        return "int"
    if ret == "void":
        return "void"
    if "IshCancellationToken" in ret:
        return "nint"
    raise SystemExit(f"unsupported return type {ret}")


def gen_native(spec, used):
    """NativeLib: the ish.h entry points the SDK calls (`used`: the wrapper names referenced by the other generated files
    and the kernel; ish_ffi_free is always bound for Take) and the completion callback trampoline. The classic callback
    entry points are not bound: every host callback goes through a completion entry point."""
    protos = [(r, n, p) for r, n, p in spec.protos + completion_protos(spec)
              if n == "ish_ffi_free" or (pascal(fn_short(n)) in used and not any(q.cls in ("cb", "free") for q in p))]
    L = HEAD + ["using System.Runtime.CompilerServices;", "using System.Runtime.InteropServices;", "", f"namespace {NS}.Native;", "",
                summary("The P/Invoke layer: library loading, one wrapper per ish.h entry point the SDK calls and the completion "
                        "callback trampoline. It contains no behaviour beyond marshalling C types."),
                "public sealed unsafe class NativeLib : IDisposable", "{",
                "    /// <summary>The ABI major version recorded in sdks/c/abi/operations.json.</summary>",
                f"    public const uint AbiMajor = {spec.abi_major};", "",
                "    /// <summary>The first ABI minor that has every operation and host-callback behaviour this SDK uses.</summary>",
                f"    public const uint AbiMinor = {spec.ops_doc['abi_version']['minor']};", "",
                "    /// <summary>Receives every completion request and notice (user, id, name, args JSON). It is installed by the kernel, must return at once and must not throw.</summary>",
                "    public static Action<nint, ulong, string, string>? Notify;", "", "    private readonly nint _library;"]
    for ret, name, plist in protos:
        sig = ", ".join([native_param_type(p) for p in plist] + [native_ret_type(ret)])
        L.append(f"    private readonly delegate* unmanaged[Cdecl]<{sig}> _{fn_short(name)};")
    L += ["", "    /// <summary>Loads the library at path and binds the ish.h symbols the SDK calls.</summary>", "    public NativeLib(string path)", "    {",
          "        _library = NativeLibrary.Load(path);", "        try", "        {"]
    for ret, name, plist in protos:
        sig = ", ".join([native_param_type(p) for p in plist] + [native_ret_type(ret)])
        L.append(f'            _{fn_short(name)} = (delegate* unmanaged[Cdecl]<{sig}>)NativeLibrary.GetExport(_library, "{name}");')
    L += ["        }", "        catch", "        {", "            NativeLibrary.Free(_library);", "            throw;", "        }", "    }", "",
          "    /// <summary>Releases nothing: the library stays loaded for the process lifetime, because the Rust runtime owns threads that outlive any client.</summary>", "    public void Dispose() { }", "",
          "    // Copies a UTF-8 buffer and appends the NUL terminator C expects.",
          "    private static byte[] Z(byte[] utf8)", "    {", "        var copy = new byte[utf8.Length + 1];",
          "        utf8.CopyTo(copy, 0);", "        return copy;", "    }", "",
          "    private byte[] Take(byte* response)", "    {",
          '        if (response == null) throw new InvalidOperationException("ISH returned a null response pointer.");',
          "        try { return MemoryMarshal.CreateReadOnlySpanFromNullTerminated(response).ToArray(); }",
          "        finally { _free(response); }", "    }", "",
          '    private static string Text(byte* utf8) => Marshal.PtrToStringUTF8((nint)utf8) ?? "";', ""]
    for ret, name, plist in protos:
        if name == "ish_ffi_free":
            continue
        short = fn_short(name)
        params = [f"byte[] {ident(p.name)}" for p in plist if p.cls == "string"]
        if any(p.cls == "user" for p in plist):
            params.append("nint user")
        params += [f"nint {ident(p.name)}" for p in plist if p.cls == "token"]
        params += [f"{native_param_type(p)} {ident(p.name)}" for p in plist if p.cls in ("u32", "u64")]
        rt = native_ret_type(ret)
        public_ret = "byte[]" if rt == "byte*" else rt
        L += [f"    /// <summary>Wraps {name}.</summary>", f"    public {public_ret} {pascal(short)}({', '.join(params)})", "    {"]
        args, depth = [], 0
        for i, p in enumerate(plist):
            if p.cls == "string":
                L.append("    " * (depth + 2) + f"fixed (byte* s{i} = Z({ident(p.name)}))")
                depth += 1
                args.append(f"s{i}")
            elif p.cls == "user":
                args.append("user")
            elif p.cls in ("token", "u32", "u64"):
                args.append(ident(p.name))
            elif p.cls == "notify":
                args.append("(nint)(delegate* unmanaged[Cdecl]<ulong, byte*, byte*, void*, void>)&CbNotify")
        call = f"_{short}({', '.join(args)})"
        pad = "    " * (depth + 2)
        L.append(pad + {"byte*": f"return Take({call});", "void": f"{call};"}.get(rt, f"return {call};"))
        L += ["    }", ""]
    L += ["    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]",
          "    private static void CbNotify(ulong id, byte* name, byte* args, void* user) => Notify!((nint)user, id, Text(name), Text(args));"]
    return "\n".join(L) + "\n}\n"


def native_uses(texts) -> set[str]:
    """The NativeLib member names the given C# sources call (`Lib.Name(`, `lib.Name(`)."""
    return {m.group(1) for t in texts for m in re.finditer(r"\b[Ll]ib\.([A-Z]\w*)\(", t)}


# --------------------------------------------------------------------------------------
# ish/ generation: records and enums from JSON Schema
# --------------------------------------------------------------------------------------

VALUE_TYPES = {"long", "double", "bool", "ulong", "JsonElement"}


class Types:
    def __init__(self):
        self.out = []  # text blocks
        self.names = set()
        self.fields = {}  # record name -> {json property: (C# property, C# type without optional marker, declared type)}
        self.enum_members = {}  # enum name -> {value: member}
        self.defs = {}  # $defs of the schema root being generated, for local $ref
        self.def_types = {}  # (definition name, canonical definition) -> (C# type, category)
        self.unions = {}  # C# type -> (definition name, definition, defs): oneOf definitions
        self.reserved = set()  # names the hand-written kernel or the fixed generated classes own
        self.direction = "request"  # of the operation payload root being generated (init accessors are emitted for requests only)

    def unique(self, name):
        base, n = name, 2
        while name in self.names or name in self.reserved:
            name = f"{base}{n}"
            n += 1
        self.names.add(name)
        return name

    def ref_type(self, reference):
        """C# type of a local `#/$defs/<name>` reference. The same definition (by name and content) maps to one type
        even when several operation schemas repeat it, so the workflow graph types exist once."""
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
        if definition.get("type") == "object" and definition.get("properties"):
            cname = self.unique(pascal(name))
            self.def_types[key] = (cname, "struct")
            self.record(cname, definition, reserved=True)
            return self.def_types[key]
        self.def_types[key] = self.cs_type(definition, pascal(name))
        return self.def_types[key]

    def root(self, name, schema, direction):
        """Record for an operation payload root; a response that is not restricted to a JSON object stays a JsonElement."""
        self.defs = schema.get("$defs", {})
        self.direction = direction
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        if direction == "response" and ts != ["object"]:
            return "JsonElement"
        return self.record(name, schema)

    def cs_type(self, schema, hint):
        """Return (C# type, category); category is scalar|struct|list|map|any. `any` is `object?`: any JSON value going
        in, a JsonElement coming back."""
        if schema is True or schema == {} or schema is None:
            return "object?", "any"
        if "x-ish-type" in schema:  # an already generated type (value_types.json)
            return schema["x-ish-type"], "struct"
        if "$ref" in schema:
            return self.ref_type(schema["$ref"])
        t = schema.get("type")
        ts = [t] if isinstance(t, str) else list(t or [])
        nonnull = [x for x in ts if x != "null"]
        if len(nonnull) != 1:
            return "object?", "any"
        k = nonnull[0]
        if k == "string":
            vals = schema.get("enum", [])
            enum = [v for v in vals if isinstance(v, str)]
            if enum and all(isinstance(v, str) or v is None for v in vals):
                return self.enum(hint, enum), "scalar"
            return "string", "scalar"
        if k == "integer":
            return "long", "scalar"
        if k == "number":
            return "double", "scalar"
        if k == "boolean":
            return "bool", "scalar"
        if k == "array":
            return f"IReadOnlyList<{self.element(schema.get('items'), hint + 'Item')}>", "list"
        if k == "object":
            if schema.get("properties"):
                return self.record(hint, schema), "struct"
            ap = schema.get("additionalProperties", True)
            inner = self.element(ap, hint + "Value") if isinstance(ap, dict) else "object?"
            return f"IReadOnlyDictionary<string, {inner}>", "map"
        return "object?", "any"

    def element(self, schema, hint):
        """Type of a list item or map value, nullable when its schema admits null."""
        inner, cat = self.cs_type(schema, hint)
        t = schema.get("type") if isinstance(schema, dict) else None
        if cat != "any" and isinstance(t, list) and "null" in t:
            inner += "?"
        return inner

    def enum(self, name, values):
        name = self.unique(name)
        derived = name
        name = canonical_enum_names().get(derived, derived)
        if name != derived:
            if name in self.names:
                raise SystemExit(f"canonical surface enum {name} (of {derived}) collides with another generated type")
            self.names.add(name)
        rows, seen = [], set()
        for v in values:
            member = pascal(re.sub(r"[^0-9A-Za-z_]+", "_", v) or "Empty")
            while member in seen or member == name:
                member += "_"
            seen.add(member)
            rows.append((member, v))
        self.enum_members[name] = {v: m for m, v in rows}
        # Members start at 1: the zero value is "unset", and encoding it is refused instead of sending a wrong member.
        L = [summary("Generated from the Rust JSON Schema (closed set of strings)."), f"public enum {name}", "{"]
        L += [f"    [JsonStringEnumMemberName({json.dumps(v)})] {m}" + (" = 1," if i == 0 else ",") for i, (m, v) in enumerate(rows)]
        L += ["}", ""]
        self.out.append("\n".join(L))
        return name

    def record(self, name, schema, reserved=False):
        if not reserved:
            name = self.unique(name)
        derived = name  # nested type names derive from the schema-derived name; the record takes its canonical surface name
        name = canonical_struct_names().get(derived, derived)
        if name != derived:
            if name in self.names or name in getattr(self, "reserved", ()):
                raise SystemExit(f"canonical surface type {name} (of {derived}) collides with another generated type")
            self.names.add(name)
        props = schema.get("properties", {})
        required = set(schema.get("required", []))
        open_ = schema.get("additionalProperties", True) is not False
        used = {name, "Extra", "EqualityContract"}
        rows = []
        self.fields[name] = RequestFields(name, lambda prop: (pascal(prop), "object", "object?"))
        for pname in sorted(props):
            ps = props[pname]
            cname = pascal(pname)
            while cname in used:
                cname += "_"
            used.add(cname)
            ct, cat = self.cs_type(ps, derived + pascal(pname))
            t = ps.get("type") if isinstance(ps, dict) else None
            nullable = isinstance(t, list) and "null" in t
            is_req = pname in required
            declared, default = ct, ""
            if cat != "any":
                if not is_req or nullable:
                    declared = ct + "?"
                elif ct == "string":
                    default = ' = "";'
                elif cat == "list":
                    default = " = [];"
                elif cat == "map":
                    default = f" = new Dictionary<string, {ct[len('IReadOnlyDictionary<string, '):-1]}>();"
                elif cat == "struct" and ct not in self.unions:
                    default = " = new();"
                elif ct in self.unions:
                    default = " = null!;"
            # An unset optional member is never sent; a required member is always sent (null when it is nullable).
            attrs = f'[JsonPropertyName("{pname}")' + ("" if is_req else ", JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)") + "]"
            rows.append(f"    {attrs}\n    public {declared} {cname} {{ get; init; }}{default}")
            self.fields[name][pname] = (cname, ct, declared)
        L = [summary("Generated from the Rust JSON Schema.")]
        shorthand = schema.get("x-ish-string-shorthand")
        if shorthand:  # a bare string is the value naming only that member (Rust resolves the rest)
            member, _, _ = self.fields[name][shorthand]
            arg = camel(shorthand)
            rows.append(f"    /// <summary>The value naming only its {shorthand} (the schema's string shorthand): Rust resolves the rest.</summary>\n"
                        f"    public static {name} From{pascal(shorthand)}(string {arg}) => new() {{ {member} = {arg} }};\n\n"
                        f"    /// <summary>A bare string is <see cref=\"From{pascal(shorthand)}\"/>.</summary>\n"
                        f"    public static implicit operator {name}(string {arg}) => From{pascal(shorthand)}({arg});")
        if open_:
            rows.append("    /// <summary>Members the schema does not name (the schema is open).</summary>\n"
                        "    [JsonExtensionData]\n    public Dictionary<string, object?>? Extra { get; init; }")
        elif self.direction == "request" and not reserved:  # responses and shared $defs types tolerate members a newer Rust adds
            L.append("[JsonUnmappedMemberHandling(JsonUnmappedMemberHandling.Disallow)]")
        L += [f"public sealed record {name}", "{", "\n\n".join(rows), "}", ""] if rows else [f"public sealed record {name};", ""]
        self.out.append("\n".join(L))
        return name


RUNTIME_CS = """\
{banner}
#nullable enable

using System.Text.Encodings.Web;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Text.Json.Serialization.Metadata;

namespace {ns};

/// <summary>JSON encoding shared by every generated type.</summary>
internal static class IshJson
{{
    /// <summary>Unset optional members are omitted per property, enums travel as their schema strings (an unset or
    /// unknown enum value is refused), and a member Rust omits decodes to its default.</summary>
    public static readonly JsonSerializerOptions Options = new()
    {{
        Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
        MaxDepth = {json_max_depth},
        Converters = {{ new JsonStringEnumConverter(null, allowIntegerValues: false), new NonFiniteDouble() }},
        TypeInfoResolver = new DefaultJsonTypeInfoResolver(),
    }};

    internal static byte[] Bytes(object? value) => JsonSerializer.SerializeToUtf8Bytes(value, Options);

    internal static string Text(object? value) => JsonSerializer.Serialize(value, Options);

    /// <summary>Parses JSON text sent by Rust; an empty string is an empty object.</summary>
    internal static JsonElement Parse(string text)
    {{
        using var document = JsonDocument.Parse(text.Length == 0 ? "{{}}" : text);
        return document.RootElement.Clone();
    }}
}}

/// <summary>Writes a non-finite double as the bare JSON token NaN, Infinity or -Infinity, so Rust (not the SDK) rejects the
/// payload (invalid_argument). Integers travel as their exact JSON text (JsonElement keeps it).</summary>
internal sealed class NonFiniteDouble : JsonConverter<double>
{{
    /// <inheritdoc/>
    public override double Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => reader.GetDouble();

    /// <inheritdoc/>
    public override void Write(Utf8JsonWriter writer, double value, JsonSerializerOptions options)
    {{
        if (double.IsFinite(value)) writer.WriteNumberValue(value);
        else writer.WriteRawValue(double.IsNaN(value) ? "NaN" : value > 0 ? "Infinity" : "-Infinity", skipInputValidation: true);
    }}
}}
"""

CLIENT_CS = """\
{banner}
#nullable enable

using System.Text;
using System.Text.Json;
using {ns}.Kernel;

namespace {ns};

/// <summary>A failure reported by the Rust core or by a host callback. Its properties mirror the error envelope:
/// {{"ok":false,"error":...,"code":...,"details":...}}. A failed envelope surfaces as the typed subclass of its code
/// (see Errors.g.cs, from crates/ish-core/schemas/error-codes.json); InnerException is exactly the host exception the
/// envelope's details.callback_id names, when it names one.</summary>
public partial class IshException : Exception
{{
    private static readonly JsonSerializerOptions Compact = new() {{ DefaultIgnoreCondition = System.Text.Json.Serialization.JsonIgnoreCondition.WhenWritingNull }};

    // The failure report Rust parses for every failed host request: compact JSON {{"type", "message"}} plus "code" and
    // "details" when the exception is an IshException that carries them.
    internal static string Report(Exception error) => JsonSerializer.Serialize(new
    {{
        type = error.GetType().Name, message = error.Message, code = (error as IshException)?.Code, details = (error as IshException)?.Details,
    }}, Compact);

    /// <summary>Creates the error a host raises: message, code, details (any JSON value, serialized) and the exception
    /// that caused it (InnerException). The kernel reports code and details to Rust.</summary>
    public IshException(string message, string? code = null, object? details = null, Exception? cause = null)
        : this(message, null, cause, code!, details)
    {{
    }}

    // A failure; innerException is a host-callback or decoding failure, when that is what stopped the call.
    internal IshException(string message, string? responseJson, Exception? innerException) : base(message, innerException) =>
        ResponseJson = responseJson;

    // A failed envelope's error: Rust's error text verbatim (no SDK text), code and details.
    internal IshException(string? message, string? responseJson, Exception? innerException, JsonElement envelope) : base(message, innerException)
    {{
        ResponseJson = responseJson;
        {envelope_init};
    }}

    // A typed error a host constructs: its type's code and the details (serialized to JSON).
    private protected IshException(string message, string? responseJson, Exception? innerException, string? code, object? details) : base(message, innerException)
    {{
        ResponseJson = responseJson;
        Code = code;
        Details = details is null ? null : JsonSerializer.SerializeToElement(details, IshJson.Options);
    }}

{error_props}

    // The raw envelope, when there was one (diagnostics).
    internal string? ResponseJson {{ get; }}

{callback_props}

    private protected JsonElement? Detail(string name) =>
        Details is {{ ValueKind: JsonValueKind.Object }} details && details.TryGetProperty(name, out var value) && value.ValueKind != JsonValueKind.Null ? value : null;

    private protected string? DetailText(string name) => Detail(name) is {{ ValueKind: JsonValueKind.String }} value ? value.GetString() : null;

    private protected long? DetailInteger(string name) => Detail(name) is {{ ValueKind: JsonValueKind.Number }} value && value.TryGetInt64(out var number) ? number : null;

    private protected double? DetailNumber(string name) => Detail(name) is {{ ValueKind: JsonValueKind.Number }} value ? value.GetDouble() : null;

    private protected bool? DetailBoolean(string name) => Detail(name) is {{ ValueKind: JsonValueKind.True or JsonValueKind.False }} value ? value.GetBoolean() : null;

    internal static JsonElement? Member(JsonElement envelope, string name) =>
        envelope.ValueKind == JsonValueKind.Object && envelope.TryGetProperty(name, out var value) && value.ValueKind != JsonValueKind.Null ? value : null;

    internal static string? MemberText(JsonElement envelope, string name) =>
        Member(envelope, name) is {{ }} value ? (value.ValueKind == JsonValueKind.String ? value.GetString() : value.GetRawText()) : null;

    // The cause of a failed envelope: the host exception kept under details.callback_id (by the call's session, then by
    // a session whose requests outlive their call).
    internal static Exception? CauseOf(JsonElement envelope, Func<ulong, Exception?>? failures)
    {{
        if (Member(envelope, "details") is not {{ ValueKind: JsonValueKind.Object }} details || !details.TryGetProperty("callback_id", out var id)
            || id.ValueKind != JsonValueKind.Number || !id.TryGetUInt64(out var callbackId)) return null;
        return failures?.Invoke(callbackId) ?? KernelClient.LiveFailure(callbackId);
    }}
}}

/// <summary>A loaded ISH core. Generated from Rust's operation manifest, JSON Schemas and C header: every method
/// forwards to the kernel and contains no behaviour of its own.</summary>
public sealed partial class IshClient : IDisposable
{{
    internal readonly KernelClient K;

    /// <summary>A client of the process's native library, loaded and ABI-checked on first use (NativeLoader). Library
    /// lookup, the same in every ISH SDK: the explicit path (loaded as given); else ISH_NATIVE_LIBRARY, which must name an
    /// existing file; else the library bundled next to the application; else the platform file name for the system
    /// loader. One library is loaded per process: a later path naming another file fails.</summary>
    public IshClient(string? libraryPath = null) => K = new KernelClient(libraryPath);

    /// <summary>The lowest ABI minor version this SDK was generated against; older libraries lack operations it calls.</summary>
    internal const uint MinAbiMinor = {abi_minor};

    /// <summary>The loaded library's encoded ABI version.</summary>
    public uint AbiVersion => K.Lib.AbiVersion();

    /// <summary>Closes this client; later calls fail. The native library stays loaded for the process lifetime.</summary>
    public void Dispose() => K.Dispose();

    /// <summary>Calls any operation by name and returns the envelope's data. Prefer the typed methods.</summary>
    public JsonElement Invoke(string operation, object? payload = null) =>
        DecodeEnvelope(K.Call(Encoding.UTF8.GetBytes(operation), payload is null ? "{{}}"u8.ToArray() : IshJson.Bytes(payload)));

    /// <summary>Invoke on the thread pool.</summary>
    public Task<JsonElement> InvokeAsync(string operation, object? payload = null) => Task.Run(() => Invoke(operation, payload));

    internal TResponse Call<TResponse>(string operation, object request) => Decode<TResponse>(Invoke(operation, request));

    internal Task<TResponse> CallAsync<TResponse>(string operation, object request) => Task.Run(() => Call<TResponse>(operation, request));

    internal static TResponse Decode<TResponse>(JsonElement data)
    {{
        try {{ return data.Deserialize<TResponse>(IshJson.Options)!; }}
        catch (JsonException error)
        {{
            throw new IshException($"Rust returned data that does not match the published schema: {{error.Message}}", data.GetRawText(), error);
        }}
    }}

    // failures are the host failures of the call's completion session (see CauseOf).
    internal static JsonElement DecodeEnvelope(byte[] raw, Func<ulong, Exception?>? failures = null)
    {{
        JsonElement envelope;
        try
        {{
            using var document = JsonDocument.Parse(raw);
            envelope = document.RootElement.Clone();
        }}
        catch (JsonException error)
        {{
            throw new IshException($"invalid envelope: {{error.Message}}", Encoding.UTF8.GetString(raw), error);
        }}
        if (envelope.ValueKind != JsonValueKind.Object || !envelope.TryGetProperty("ok", out var ok) || ok.ValueKind != JsonValueKind.True)
        {{
            throw IshException.FromEnvelope(envelope, Encoding.UTF8.GetString(raw), IshException.CauseOf(envelope, failures));
        }}
        if (!envelope.TryGetProperty("data", out var data))
            throw new IshException("successful envelope without data", Encoding.UTF8.GetString(raw), null);
        return data;
    }}

    // Runs a completion entry point under cancellationToken, serving its requests with serve: the envelope's data, or its
    // typed IshException whose InnerException is the host failure the envelope names (details.callback_id).
    internal JsonElement Complete(CompletionHandler serve, CancellationToken cancellationToken, Func<nint, nint, byte[]> run)
    {{
        var (raw, failures) = K.Run(serve, cancellationToken, run);
        return DecodeEnvelope(raw, id => failures.GetValueOrDefault(id));
    }}

    // Runs body with a native cancellation token id (ish_ffi_cancellation_token_create) that cancellation cancels, for a
    // request member that takes one; 0 when cancellation can never fire.
    internal T WithTokenId<T>(CancellationToken cancellation, Func<ulong, T> body)
    {{
        if (!cancellation.CanBeCanceled) return body(0);
        var id = K.Lib.CancellationTokenCreate();
        try {{ using (cancellation.Register(() => K.Lib.CancellationTokenCancelId(id))) return body(id); }}
        finally {{ K.Lib.CancellationTokenRelease(id); }}
    }}

    // Opens a Rust handle whose requests outlive the call (a storage connector, a fleet, an HTTP server): serve answers
    // them until Rust's closing notice. A refused open releases the session at once, since no notice follows.
    internal TResponse Retain<TResponse>(CompletionHandler serve, Func<nint, byte[]> open)
    {{
        var (raw, release) = K.Retain(serve, null, open);
        try {{ return Decode<TResponse>(DecodeEnvelope(raw)); }}
        catch
        {{
            release();
            throw;
        }}
    }}

    /// <summary>Releases a Rust handle ({close_op!r}).</summary>
    internal void CloseHandle(string id) => Invoke(Ops.{close_pn}, new Dictionary<string, object?> {{ ["handle"] = id }});
}}
"""

CSPROJ = """\
<!-- Code generated by sdks/generator/generate.py; DO NOT EDIT. -->
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net10.0</TargetFramework>
    <ImplicitUsings>enable</ImplicitUsings>
    <Nullable>enable</Nullable>
    <AllowUnsafeBlocks>true</AllowUnsafeBlocks>
    <TreatWarningsAsErrors>true</TreatWarningsAsErrors>
    <GenerateDocumentationFile>true</GenerateDocumentationFile>
    <NoWarn>$(NoWarn);CS1591</NoWarn>
    <RootNamespace>Ish.Harness</RootNamespace>
    <AssemblyName>Ish.Harness</AssemblyName>
    <PackageId>Ish.Harness</PackageId>
    <Version>0.1.6</Version>
    <Description>Native .NET bindings for the ISH agent runtime, generated from the Rust core's published specs.</Description>
    <Authors>ISH Contributors</Authors>
    <PackageLicenseExpression>Apache-2.0</PackageLicenseExpression>
    <PackageProjectUrl>https://github.com/ish-harness/ish-harness/tree/main/sdks/csharp</PackageProjectUrl>
    <RepositoryUrl>https://github.com/ish-harness/ish-harness</RepositoryUrl>
    <PackageReadmeFile>README.md</PackageReadmeFile>
    <GeneratePackageOnBuild>false</GeneratePackageOnBuild>
    <PackageTags>ai;agents;harness;workflows;rust</PackageTags>
  </PropertyGroup>
  <ItemGroup>
    <Compile Remove="tests/**/*.cs" />
    <Compile Remove="conformance/**/*.cs" />
    <Compile Remove="examples/**/*.cs" />
    <Compile Remove="**/bin/**;**/obj/**" />
    <InternalsVisibleTo Include="Ish.Harness.Tests" />
    <InternalsVisibleTo Include="Conformance" />
    <None Include="README.md" Pack="true" PackagePath="\\" />
    <None Include="../../LICENSE" Pack="true" PackagePath="\\" />
    <!-- NuGet selects the matching Rust runtime library for the consumer's RID. -->
    <None Update="runtimes/**/*" Pack="true" PackagePath="%(RecursiveDir)%(Filename)%(Extension)" />
  </ItemGroup>
</Project>
"""


def gen_ops(spec, T):
    methods, consts, typed, names = [], [], {}, {}
    for op in spec.ops:
        pn = pascal(op)
        if pn in names:
            raise SystemExit(f"operation names collide: {op} / {names[pn]}")
        names[pn] = op
        consts.append((pn, op))
    missing = [op for op in spec.ops if op not in spec.schemas]
    if missing:
        raise SystemExit(f"operations without a schema (the C# target emits typed methods only): {missing}")
    for op in spec.ops:
        pn = pascal(op)
        sch = spec.schemas[op]
        rq = T.root(pn + "Request", sch["request_schema"], "request")
        rs = T.root(pn + "Response", sch["response_schema"], "response")
        typed[op] = (rq, rs)
        optional = not sch["request_schema"].get("required")
        if op in RUST_INTERNAL:  # Rust-internal: types and constant only, no public method
            continue
        if op in spec.host_ops:  # emitted by csharp_host: these take the host handler table
            continue
        param = f"{rq}? request = null" if optional else f"{rq} request"
        arg = f"request ?? new {rq}()" if optional else "request"
        methods += [
            f"    /// <summary>Calls Rust operation {op!r}.</summary>",
            f"    public {rs} {pn}({param}) => Call<{rs}>(Ops.{pn}, {arg});", ""]
        token = T.fields[rq].get("cancellation_token")
        if token:  # Rust ends the call with stream_cancelled when the token it names fires: the CancellationToken maps to it
            methods += [
                f"    /// <summary>Calls Rust operation {op!r} on the thread pool. Cancelling cancellationToken cancels the native token sent as"
                " cancellation_token (unless request sets one), so Rust ends the call with stream_cancelled.</summary>",
                f"    public Task<{rs}> {pn}Async({rq} request, CancellationToken cancellationToken = default) => Task.Run(() => request.{token[0]} is not null ? {pn}(request)",
                f"        : WithTokenId(cancellationToken, id => {pn}(id == 0 ? request : request with {{ {token[0]} = ({token[1].rstrip('?')})id }})), CancellationToken.None);", ""]
        else:  # Rust cannot cancel the call once it runs, so no token is taken
            methods += [
                f"    /// <summary>Calls Rust operation {op!r} on the thread pool.</summary>",
                f"    public Task<{rs}> {pn}Async({param}) => CallAsync<{rs}>(Ops.{pn}, {arg});", ""]
    return methods, consts, typed


def with_fields(T, record, values):
    """`with { A = x, B = y }` for the given {json property: C# expression}."""
    return "with { " + ", ".join(f"{T.fields[record][p][0]} = {v}" for p, v in values.items()) + " }"


def gen_handles(spec, typed, T):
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
    L = HEAD + ["using System.Text.Json;", "", f"namespace {NS};", ""]
    for prefix in sorted(creators):
        tname = T.unique(pascal(prefix) + "Handle")
        L += [summary(f"A Rust-owned {prefix} handle; Dispose releases it in Rust (operation {HANDLE_CLOSE_OP!r})."),
              f"internal sealed class {tname}(IshClient client, string id) : IDisposable", "{", "    private int _disposed;", "",
              "    /// <summary>The handle id Rust issued.</summary>", "    public string Id { get; } = id;", "",
              "    /// <summary>Releases the handle in Rust; later calls are no-ops.</summary>", "    public void Dispose()", "    {",
              "        if (Interlocked.Exchange(ref _disposed, 1) == 0) client.CloseHandle(Id);", "    }"]
        for op in takers.get(prefix, []):
            rq, rs = typed[op]
            meth = pascal(op[len(prefix) + 1:])
            if meth in ("Dispose", "Id", tname):
                meth += "Op"
            if op in spec.host_ops:
                L += csharp_host.host_taker(op, meth, rq, rs, with_fields(T, rq, {'handle': 'Id'}))
                continue
            free_required = [p for p in schemas[op]["request_schema"].get("required", []) if p != "handle"]
            param = f"{rq} req" if free_required else f"{rq}? req = null"
            source = "req" if free_required else f"(req ?? new {rq}())"
            L += ["", f"    /// <summary>Calls {op!r} with this handle.</summary>",
                  f"    public {rs} {meth}({param}) => client.{pascal(op)}({source} {with_fields(T, rq, {'handle': 'Id'})});"]
        L += ["}", ""]
    L += ["public sealed partial class IshClient", "{"]
    for prefix, cops in sorted(creators.items()):
        tname = pascal(prefix) + "Handle"
        for op in cops:
            rq, rs = typed[op]
            optional = not schemas[op]["request_schema"].get("required")
            param = f"{rq}? req = null" if optional else f"{rq} req"
            handle_optional = "handle" not in schemas[op]["response_schema"].get("required", [])
            value = (f'{pascal(op)}(req).Handle ?? throw new IshException("{op} returned no handle")' if handle_optional
                     else f"{pascal(op)}(req).Handle")
            L += [f"    /// <summary>Calls {op!r} and wraps the returned handle.</summary>",
                  f"    internal {tname} {pascal(op)}Handle({param}) => new(this, {value});", ""]
    return "\n".join(L).rstrip("\n") + "\n}\n"


def ctor_params(cfields):
    """Constructor parameters for constructor_fields: required ones first, optional ones nullable with a null default."""
    req = [f"{c['type']} {c['param']}" for c in cfields.values() if not c["optional"]]
    opt = [f"{c['type']} {c['param']} = null" for c in cfields.values() if c["optional"]]
    return req, opt


def facade_ctor_fields(T, typed, hc, f):
    """{field: {field, prop, param, type, optional}} for a facade's constructor_fields. A field is an optional argument when
    every request carrying it leaves it optional; its type is the carriers' C# type."""
    records = [typed[m["op"]][0] for m in f["methods"]] + [hc[c["entry"]]["req"] for c in f.get("callback_methods", [])]
    if f.get("graph"):
        records.append(hc[f["graph"]["run"]]["req"])
    out = {}
    for field in f.get("constructor_fields", []):
        declared = [T.fields[r][field][2] for r in records if field in T.fields.get(r, {})]
        optional = all(d.endswith("?") for d in declared)
        base = declared[0].rstrip("?")
        out[field] = {"field": field, "prop": pascal(field), "param": ident(camel(field)), "type": base + ("?" if optional else ""),
                      "optional": optional}
    return out


class CProp(str):
    """A constructor field's C# property name, carrying its C# type (`ctype`)."""
    ctype = ""


def cvalue(T, record, p, prop):
    """prop as the value of record's member p: an enum generated for the same field of another request is cast (the two
    enums list the same values in the same order)."""
    declared = T.fields[record][p][2]
    want, have = declared.rstrip("?"), getattr(prop, "ctype", "").rstrip("?")
    if have and want != have and want in T.enum_members and have in T.enum_members:
        return f"({declared}){prop}"
    return prop


def fill_unset(T, record, var, cprops):
    """`with` members filling the constructor fields a request leaves unset (null, or an empty required string)."""
    out = {}
    for p, prop in cprops.items():
        if p not in T.fields[record]:
            continue
        cname, _, declared = T.fields[record][p]
        prop = cvalue(T, record, p, prop)
        if declared.endswith("?"):
            out[p] = f"{var}.{cname} ?? {prop}"
        elif declared == "string":
            out[p] = f"string.IsNullOrEmpty({var}.{cname}) ? {prop} : {var}.{cname}"
        elif declared in T.enum_members:  # an enum request member is unset at its default (zero) value
            out[p] = f"EqualityComparer<{declared}>.Default.Equals({var}.{cname}, default) ? {prop} : {var}.{cname}"
        else:
            raise SystemExit(f"constructor field {p}: cannot tell when {record}.{cname} ({declared}) is unset")
    return out


def facade_uses_head(T, typed, schemas, cls, doc, uses, uk, owner_cls, cfields, graph):
    """Class head of a facade carrying a handle of a kind another facade owns (facades.json `uses_handle`)."""
    kind = uses["kind"]
    req_p, opt_p = ctor_params(cfields)
    args = ", ".join(c["param"] for c in cfields.values())
    tail = (", " + args) if args else ""
    own = ident(camel(kind))
    cop = uk["close"]
    crq = typed[cop][0]
    L = [summary(doc + f" It carries a Rust {kind} handle that {owner_cls} owns: the handle member of every request is filled by the "
                 "facade, and Dispose releases the handle only when this facade created it (or wraps it with FromHandle)."),
         f"public sealed partial class {cls} : IDisposable", "{", "    private readonly IshClient client;", "    private readonly bool _owned;",
         "    private int _disposed;", ""]
    # A required persistence store is reported to Rust (persistence.argument.check); other owners keep the host null check.
    required = f"Functions.RequirePersistence({own})" if owner_cls == "PersistenceStore" else f"AgentRules.Required(nameof({own}), {own})"
    if uses["create"]:
        op = uk["creator"]
        rq, rs = typed[op]
        needs_req = bool(schemas[op]["request_schema"].get("required"))
        created = f"client.{pascal(op)}({'req' if needs_req else f'req ?? new {rq}()'}).Handle"
        if T.fields[rs]["handle"][2].endswith("?"):
            created += f' ?? throw new IshException("{op} returned no handle")'
        params = ["IshClient client"] + req_p + ([f"{rq} req"] if needs_req else []) + opt_p + ([] if needs_req else [f"{rq}? req = null"])
        L += [f"    /// <summary>Calls Rust operation {op!r} and owns the returned handle.</summary>",
              f"    public {cls}({', '.join(params)}) : this(client, {created}, true{tail})", "    {", "    }", "",
              f"    /// <summary>Uses the handle {own} owns; Dispose leaves it open.</summary>",
              f"    public {cls}({', '.join(['IshClient client'] + req_p + [f'{owner_cls} {own}'] + opt_p)})",
              (f"        : this(client, {required}.Handle, false{tail})" if owner_cls == "PersistenceStore"
               else f"        : this(client, {own}?.Handle ?? \"\", false{tail})"), "    {", "    }", ""]
    else:
        L += [f"    /// <summary>Uses the handle owner owns; Dispose leaves it open.</summary>",
              f"    public {cls}({', '.join([f'{owner_cls} {own}'] + req_p + opt_p)})",
              f"        : this({required}.Client, {own}.Handle, false{tail})", "    {", "    }", ""]
    private_params = ["IshClient client", "string handle", "bool owned"] + [c["type"] + " " + c["param"] for c in cfields.values()]
    L += [f"    private {cls}({', '.join(private_params)})",
          "    {", "        this.client = Functions.RequireClient(client);", "        Handle = handle;", "        _owned = owned;"]
    L += [f"        {c['prop']} = {c['param']};" for c in cfields.values()] + ["    }", ""]
    L += ["    /// <summary>Wraps a handle Rust already issued; Dispose releases it.</summary>",
          f"    public static {cls} FromHandle({', '.join(['IshClient client', 'string handle'] + req_p + opt_p)}) => new(client, handle, true{tail});", "",
          "    /// <summary>The Rust handle id.</summary>", "    public string Handle { get; }", ""]
    for c in cfields.values():
        L += [f"    /// <summary>The {c['field']!r} member every request gets unless it sets its own.</summary>", f"    public {c['type']} {c['prop']} {{ get; }}", ""]
    L += [f"    /// <summary>Releases an owned handle (operation {cop!r}); a borrowed handle stays open. Later calls are no-ops.</summary>",
          "    public void Dispose()", "    {",
          f"        if (Interlocked.Exchange(ref _disposed, 1) == 0 && _owned) client.{pascal(cop)}(new {crq} {{ {T.fields[crq][uk['request_field']][0]} = Handle }});",
          "    }"]
    return L


def facade_callback_method(T, hc, c, hk, cprops, taken):
    """A facades.json callback method: the entry's request (handle and constructor fields filled) plus the host step callback;
    the CancellationToken reaches the entry's Rust token."""
    e = hc[c["entry"]]
    req, resp, base = e["req"], e["resp"], e["base"]
    name = pascal(c["name"])
    if name in taken or name + "Async" in taken:
        raise SystemExit(f"facade method {name} collides")
    taken |= {name, name + "Async"}
    sets = ({hk["request_field"]: "Handle"} if hk and hk["request_field"] in T.fields[req] else {}) | fill_unset(T, req, "req", cprops)
    filled = f"req {with_fields(T, req, sets)}" if sets else "req"
    tail = "" if c["result"] == "*" else f".{T.fields[resp][c['result']][0]}"
    ret = resp if c["result"] == "*" else T.fields[resp][c["result"]][2]
    asyncf = "Func<JsonElement, CancellationToken, ValueTask<object?>>"
    if c.get("reserved"):
        return facade_reserved_callback_method(T, e, c, name, filled, tail, ret, asyncf)
    return ["", summary(f"Runs {c['entry']} with req (the handle and constructor members filled in); execute serves the step.", "    "),
            f"    public {ret} {name}({req} req, Func<JsonElement, object?> execute) => client.{base}Handler({filled}, execute){tail};", "",
            summary(f"{name} with an asynchronous execute; cancellationToken reaches execute and cancels the run in Rust.", "    "),
            f"    public {ret} {name}({req} req, {asyncf} execute, CancellationToken cancellationToken = default) =>",
            f"        client.{base}Handler({filled}, execute, cancellationToken){tail};", "",
            summary(f"{name} with an asynchronous execute, on the thread pool; cancellationToken cancels the run in Rust.", "    "),
            f"    public async Task<{ret}> {name}Async({req} req, {asyncf} execute, CancellationToken cancellationToken = default) =>",
            f"        (await client.{base}HandlerAsync({filled}, execute, cancellationToken).ConfigureAwait(false)){tail};", "",
            summary(f"{name}Async with a synchronous execute, on the thread pool; cancellationToken cancels the run in Rust.", "    "),
            f"    public Task<{ret}> {name}Async({req} req, Func<JsonElement, object?> execute, CancellationToken cancellationToken = default) =>",
            f"        {name}Async(req, (input, _) => ValueTask.FromResult(execute(input)), cancellationToken);"]


def facade_reserved_callback_method(T, e, c, name, filled, tail, ret, asyncf):
    """A callback method with facades.json `reserved`: one optional host function per reserved name (null: not registered,
    Rust decides) besides execute; the registered member names the request's dispatch member and the reserved names served."""
    req, resp, base, d = e["req"], e["resp"], e["base"], e["dispatch"]
    reg, by = T.fields[req][d["registered_field"]][0], T.fields[req][d["by"]][0]
    params = [(r, camel(r.removeprefix("__ish_"))) for r in c["reserved"]]
    sync_params = ", ".join(f"Func<JsonElement, object?>? {n} = null" for _, n in params)
    async_params = ", ".join(f"{asyncf}? {n} = null" for _, n in params)
    names = ", ".join(n for _, n in params)
    lift = lambda n: f"{n} is null ? null : new {asyncf}((input, _) => ValueTask.FromResult({n}(input)))"
    body = ["    {", "        AgentRules.Required(nameof(execute), execute);", "        var handlers = new Dictionary<string, AsyncStepHandler>();",
            f"        var listed = req.{reg} is not null;",
            f"        var registered = listed ? new List<string>(req.{reg}!) : new List<string> {{ req.{by} }};"]
    for r, n in params:
        body += [f"        if ({n} is not null)", "        {", f"            handlers[{json.dumps(r)}] = (_, input, token) => {n}(input, token);",
                 f"            if (!listed) registered.Add({json.dumps(r)});", "        }"]
    body += [f"        var payload = IshJson.Bytes(({filled}) with {{ {reg} = registered.ToArray() }});",
             f"        return IshClient.Decode<{resp}>(client.Complete(IshClient.Steps(handlers, (_, input, token) => execute(input, token)), cancellationToken,",
             f"            (user, token) => client.K.Lib.{base}Completion(payload, user, token, 0))){tail};", "    }"]
    return ["", summary(f"Runs {c['entry']} with req (the handle and constructor members filled in); execute serves the callback and "
                        f"{names} (null: not registered, Rust decides) the reserved callback of the same name.", "    "),
            f"    public {ret} {name}({req} req, Func<JsonElement, object?> execute, {sync_params}) =>",
            f"        {name}(req, (input, _) => ValueTask.FromResult(execute(input)), " + ", ".join(lift(n) for _, n in params) + ");", "",
            summary(f"{name} with asynchronous callbacks; cancellationToken cancels the run in Rust and the token of every callback in flight.", "    "),
            f"    public {ret} {name}({req} req, {asyncf} execute, {async_params}, CancellationToken cancellationToken = default)",
            *body, "",
            summary(f"{name} with asynchronous callbacks, on the thread pool.", "    "),
            f"    public Task<{ret}> {name}Async({req} req, {asyncf} execute, {async_params}, CancellationToken cancellationToken = default) =>",
            f"        Task.Run(() => {name}(req, execute, {names}, cancellationToken), CancellationToken.None);", "",
            summary(f"{name}Async with synchronous callbacks, on the thread pool; cancellationToken cancels the run in Rust.", "    "),
            f"    public Task<{ret}> {name}Async({req} req, Func<JsonElement, object?> execute, {sync_params}, CancellationToken cancellationToken = default) =>",
            f"        {name}Async(req, (input, _) => ValueTask.FromResult(execute(input)), " + ", ".join(lift(n) for _, n in params) + ", cancellationToken);"]


def _inner(declared, prefix):
    t = declared.rstrip("?")
    assert t.startswith(prefix) and t.endswith(">"), (declared, prefix)
    return t[len(prefix):-1]


def facade_graph(T, typed, hc, cls, g, hk, cprops, taken):
    """facades.json `graph`: the facade keeps a graph builder and the inline step callbacks, validates through g['validate'] and
    runs through g['run'] with the registered callbacks."""
    e = hc[g["run"]]
    rq, rs = e["req"], e["resp"]
    gname, gtype, _ = T.fields[rq]["graph"]
    builder = gtype + "Builder"
    gf = T.fields[gtype]
    node = _inner(gf["nodes"][2], "IReadOnlyList<")
    cond = _inner(gf["conditional_edges"][2], "IReadOnlyDictionary<string, ")
    branch = _inner(T.fields[cond]["branches"][2], "IReadOnlyList<")
    reducer = _inner(gf["reducers"][2], "IReadOnlyDictionary<string, ")
    nf = T.fields[node]
    kind_type = nf["kind"][2].rstrip("?")
    members = T.enum_members[kind_type]
    step_add, map_add = "Add" + pascal("step"), "Add" + pascal("map_fan_out")
    assert "step" in members and "map_fan_out" in members
    vq, vs = typed[g["validate"]]
    init_type = T.fields[rq]["initial_state"][2]
    sets = ({hk["request_field"]: "Handle"} if hk and hk["request_field"] in T.fields[rq] else {}) | {p: cvalue(T, rq, p, prop) for p, prop in cprops.items() if p in T.fields[rq]}
    status_t = T.fields[rs]["status"][2].rstrip("?")
    pending = g.get("pending_approval")
    names = ["Entry", "AddStep", "AddJoinStep", "AddMapStep", "AddEdge", "AddParallel", "AddConditional", "SetReducer", "MaxSteps",
             "CompensateOnFailure", "Validate", "Run", "RunAsync", "Graph", "RaiseOnPendingApproval"]
    if taken & set(names):
        raise SystemExit(f"facade {cls}: graph builder names collide with {sorted(taken & set(names))}")
    taken |= set(names)
    sync_cb, async_cb = "Func<JsonElement, object?>", "Func<JsonElement, CancellationToken, ValueTask<object?>>"
    opt = "WorkflowStepOptions? options = null"
    F = {p: nf[p][0] for p in ("id", "kind", "handler", "join", "items_path", "output_key", "max_concurrency", "max_visits",
                                "requires_approval", "compensate")}
    L = ["", f"    private readonly {builder} _graph = new();",
         "    private readonly Dictionary<string, AsyncStepHandler> _steps = new(StringComparer.Ordinal);", "",
         f"    private {cls} Node(string id, {kind_type} kind, AsyncStepHandler handler, WorkflowStepOptions? options, Func<{node}, {node}> fields)", "    {",
         "        HostHandlers.Callable(\"handler\", handler);", "        lock (_steps) _steps[id] = handler;",
         f"        var node = new {node} {{ {F['id']} = id, {F['kind']} = kind, {F['handler']} = id, {F['max_visits']} = options?.MaxVisits,",
         f"            {F['requires_approval']} = options?.RequiresApproval, {F['compensate']} = options?.Compensate, {F['output_key']} = options?.OutputKey }};",
         "        _graph.AddNode(fields(node));", "        return this;", "    }", "",
         f"    private static AsyncStepHandler Inline({sync_cb} handler) =>", "        handler is null ? null! : (_, input, _) => ValueTask.FromResult(handler(input));", "",
         f"    private static AsyncStepHandler Inline({async_cb} handler) =>", "        handler is null ? null! : (_, input, token) => handler(input, token);", "",
         summary("The graph assembled so far.", "    "), f"    public {gtype} Graph => _graph.Build();", "",
         summary("Sets the entry node.", "    "), f"    public {cls} Entry(string stepId) {{ _graph.Entry(stepId); return this; }}", ""]
    step_kind, map_kind = f"{kind_type}.{members['step']}", f"{kind_type}.{members['map_fan_out']}"
    for cb, how in ((sync_cb, "a callback"), (async_cb, "an asynchronous callback")):
        L += [summary(f"Appends a step node served by {how}, registered under the node id.", "    "),
              f"    public {cls} AddStep(string id, {cb} handler, {opt}) => Node(id, {step_kind}, Inline(handler), options, node => node);", "",
              summary(f"Appends a join step node ({nf['join'][0]} = true) served by {how}.", "    "),
              f"    public {cls} AddJoinStep(string id, {cb} handler, {opt}) =>",
              f"        Node(id, {step_kind}, Inline(handler), options, node => node with {{ {F['join']} = true }});", "",
              summary(f"Appends a map_fan_out node served by {how} over the items at itemsPath, collecting results under outputKey.", "    "),
              f"    public {cls} AddMapStep(string id, {cb} handler, string itemsPath, string outputKey, long? maxConcurrency = null, {opt}) =>",
              f"        Node(id, {map_kind}, Inline(handler), options, node => node with {{ {F['items_path']} = itemsPath, {F['output_key']} = options?.OutputKey ?? outputKey, {F['max_concurrency']} = maxConcurrency }});", ""]
    L += [summary("Adds an edge.", "    "), f"    public {cls} AddEdge(string from, string to) {{ _graph.AddEdge(from, to); return this; }}", "",
         summary("Adds parallel edges from one node.", "    "),
         f"    public {cls} AddParallel(string from, params string[] targets) {{ _graph.AddParallelEdge(from, targets); return this; }}", "",
         summary("Sets the conditional edges of a node: Rust evaluates the branches in order and falls back to defaultTo.", "    "),
         f"    public {cls} AddConditional(string from, IReadOnlyList<{branch}> branches, string defaultTo)",
         f"    {{ _graph.SetConditionalEdge(from, new {cond} {{ {T.fields[cond]['branches'][0]} = branches, {T.fields[cond]['default'][0]} = defaultTo }}); return this; }}", "",
         summary("Sets the reducer of a state field.", "    "),
         f"    public {cls} SetReducer(string field, {reducer} reducer) {{ _graph.SetReducer(field, reducer); return this; }}", "",
         summary("Sets max_steps.", "    "), f"    public {cls} MaxSteps(long value) {{ _graph.MaxSteps(value); return this; }}", "",
         summary("Sets compensate_on_failure.", "    "),
         f"    public {cls} CompensateOnFailure(bool enabled) {{ _graph.CompensateOnFailure(enabled); return this; }}", "",
         summary(f"Validates the graph (Rust operation {g['validate']!r}).", "    "),
         f"    public {vs} Validate() => client.{pascal(g['validate'])}(new {vq} {{ {T.fields[vq]['graph'][0]} = _graph.Build() }});", ""]
    raise_field = T.fields[rq].get("raise_on_pending_approval")
    if raise_field:
        L += [summary("Sent as the run's raise_on_pending_approval (null: Rust's default). When true, a run Rust pauses for approval "
                      "fails with code approval_required (ApprovalRequiredException, Rust's text and details) instead of returning "
                      "status 'pending_approval'.", "    "),
              f"    public {cls} RaiseOnPendingApproval(bool? enabled) {{ _raiseOnPendingApproval = enabled; return this; }}", "",
              "    private bool? _raiseOnPendingApproval;", ""]
        sets = sets | {"raise_on_pending_approval": "_raiseOnPendingApproval"}
    run_sets = ", ".join(f"{T.fields[rq][p][0]} = {v}" for p, v in sets.items())
    L += ["    private " + rs + f" RunGraph({init_type} initialState, CancellationToken cancellationToken)", "    {",
          "        Dictionary<string, AsyncStepHandler> steps;", "        lock (_steps) steps = new(_steps, StringComparer.Ordinal);",
          f"        var response = client.{e['base']}Handlers(new {rq} {{ {gname} = _graph.Build(), {T.fields[rq]['initial_state'][0]} = initialState, {run_sets} }},",
          "            steps, null, cancellationToken);"]
    L += ["        return response;", "    }", "",
          summary("Runs the graph: each node's callback serves it. cancellationToken cancels the run in Rust before its next step.", "    "),
          f"    public {rs} Run({init_type} initialState, CancellationToken cancellationToken = default) => RunGraph(initialState, cancellationToken);", "",
          summary("Run on the thread pool; cancellationToken reaches every step and cancels the run in Rust.", "    "),
          f"    public Task<{rs}> RunAsync({init_type} initialState, CancellationToken cancellationToken = default) =>",
          "        Task.Run(() => RunGraph(initialState, cancellationToken), CancellationToken.None);"]
    return L



def gen_functions(spec, typed, T):
    """`ish/Functions.g.cs`: the stateless module functions of surface/functions.json, static methods of `Functions`, without a
    client: they run on the process-wide native library (one client opened on first use)."""
    if "Functions" in T.names:
        raise SystemExit("Functions collides with a schema type")
    T.names.add("Functions")
    L = HEAD + ["using System.Text.Json;", "", f"namespace {NS};", "", summary("The stateless module functions: one Rust operation each, on the process-wide native library."),
                "public static partial class Functions", "{",
                "    private static readonly Lazy<IshClient> Shared = new(() => new IshClient());", "",
                "    /// <summary>The client of the process-wide native library (opened on first use).</summary>", "    internal static IshClient ProcessClient => Shared.Value;", "",
                "    /// <summary>A host object that is no client has no native library to ask Rust: the SDK's one error type reports it (plumbing, not a portable rule).</summary>",
                "    internal static IshClient RequireClient(IshClient? client) => client ?? throw new IshException(\"client is required\");", ""]
    for fn in surface_functions():
        op, res = fn["op"], fn["result"]
        if op is None:  # the generic entry point
            L += [summary("Calls any Rust operation by name on the process-wide native library and returns its data.", "    "),
                  f"    public static JsonElement {pascal(fn['name'])}(string operation, object? payload = null) => Shared.Value.Invoke(operation, payload);", ""]
            continue
        rq, rs = typed[op]
        required = bool(spec.schemas[op]["request_schema"].get("required"))
        ret = rs if res == "*" else T.fields[rs][res][2]
        tail = "" if res == "*" else f".{T.fields[rs][res][0]}"
        param = f"{rq} request" if required else f"{rq}? request = null"
        source = "request" if required else f"request ?? new {rq}()"
        L += [summary(f"Calls Rust operation {op!r} on the process-wide native library." + facade_field_note(spec.schemas[op]["response_schema"], res), "    "),
              f"    public static {ret} {pascal(fn['name'])}({param}) => Shared.Value.{pascal(op)}({source}){tail};", ""]
    for c in surface_constants():
        cs = f'"{c["value"]}"' if c["type"] == "string" else str(c["value"]).lower()
        L += [summary(f"Module constant {c['name']!r} (sdks/generator/surface/functions.json).", "    "),
              f"    public const {'string' if c['type'] == 'string' else 'bool'} {pascal(c['name'])} = {cs};", ""]
    L += ["}"]
    return "\n".join(L) + "\n"


def gen_facades(spec, typed, T, hc):
    """Host classes from the Rust-owned facade spec: one generated method per spec method."""
    fs, schemas = spec.facades, spec.schemas
    kinds = fs["handle_kinds"]
    owner = {f["handle_kind"]: cls for cls, f in fs["facades"].items() if f["handle_kind"]}
    L = HEAD + ["using System.Text.Json;", "", f"namespace {NS};", ""]

    def literal(record, prop, value):
        ct = T.fields[record][prop][1]
        return f"{ct}.{T.enum_members[ct][value]}" if ct in T.enum_members else lit(value)

    for cls, f in sorted(fs["facades"].items()):
        if cls in T.names:
            raise SystemExit(f"facade {cls} collides with a schema type")
        T.names.add(cls)
        kind = f["handle_kind"]
        k = kinds.get(kind) if kind else None
        doc = f"Generated from sdks/c/abi/facades.json: each method forwards one Rust operation."
        defaults = f.get("request_defaults", [])
        props_out = f.get("constructor_response_properties", {})
        if defaults:
            carrier = next(m["op"] for m in f["methods"] if defaults[0] in T.fields[typed[m["op"]][0]])
            carrier_rq = typed[carrier][0]
            L += [summary(f"Request members set once on a {cls}; a request that leaves one unset gets it from here."), f"public sealed record {cls}Defaults", "{"]
            for d in defaults:
                cname, _, declared = T.fields[carrier_rq][d]
                L += [f"    public {declared} {cname} {{ get; init; }}"]
            L += ["}", ""]
        uses = f.get("uses_handle")
        uk = kinds[uses["kind"]] if uses else None
        cfields = facade_ctor_fields(T, typed, hc, f)
        cprops = {}
        for field, c in cfields.items():
            cprops[field] = CProp(c["prop"])
            cprops[field].ctype = c["type"]
        if k and cfields:
            raise SystemExit(f"facade {cls}: constructor_fields on a handle-owning facade are not supported")
        if uses:
            L += facade_uses_head(T, typed, schemas, cls, doc, uses, uk, owner[uses["kind"]], cfields, f.get("graph"))
        elif not k:
            req_p, opt_p = ctor_params(cfields)
            L += [summary(doc + " It holds no Rust handle."), f"public sealed partial class {cls}", "{",
                  "    private readonly IshClient client;"] + ([f"    private readonly {cls}Defaults? defaults;"] if defaults else []) + [""]
            L += ["    /// <summary>The facade over the client" + ("; defaults are request fields it fills in when a request leaves them unset" if defaults else "") + ".</summary>",
                  f"    public {cls}(" + ", ".join(["IshClient client"] + req_p + opt_p + ([f"{cls}Defaults? defaults = null"] if defaults else [])) + ")", "    {",
                  "        this.client = Functions.RequireClient(client);"] + (["        this.defaults = defaults;"] if defaults else []) \
                 + [f"        {c['prop']} = {c['param']};" for c in cfields.values()] + ["    }", ""]
            for c in cfields.values():
                L += [f"    /// <summary>The {c['field']!r} member every request gets unless it sets its own.</summary>",
                      f"    public {c['type']} {c['prop']} {{ get; }}", ""]
        else:
            op = k["creator"]
            rq, rs = typed[op]
            hfields = f.get("constructor_handle_fields", {})
            cop = k["close"]
            crq, _ = typed[cop]
            needs_req = bool(schemas[op]["request_schema"].get("required"))
            empty = not schemas[op]["request_schema"].get("properties")  # a request with no members is no parameter
            params = ["IshClient client"] + ([] if empty else [f"{rq} req" if needs_req else f"{rq}? req = null"]) \
                + [f"{owner[kd]}? {ident(kd)} = null" for kd in hfields.values()]
            q = "" if needs_req else "?"
            links = {prop: f"{ident(kd)}?.Handle ?? req{q}.{T.fields[rq][prop][0]}" for prop, kd in hfields.items()}
            source = (f"new {rq}()" if empty else "req" if needs_req else f"(req ?? new {rq}())") + (" " + with_fields(T, rq, links) if links else "")
            created = f"client.{pascal(op)}({source})"
            handle, created_handle = f"{created}.Handle", "created.Handle"
            if T.fields[rs]["handle"][2].endswith("?"):
                handle += f' ?? throw new IshException("{op} returned no handle")'
                created_handle += f' ?? throw new IshException("{op} returned no handle")'
            if props_out:
                # The creator's response is kept so the facade can expose some of its fields (e.g. a resolved directory).
                ctor = [f"    public {cls}({', '.join(params)}) : this(client, {created})", "    {", "    }", "",
                        f"    private {cls}(IshClient client, {rs} created) : this(client, {created_handle})", "    {"]
                ctor += [f"        {pascal(prop)} = created.{T.fields[rs][field][0]};" for prop, field in props_out.items()] + ["    }", ""]
            else:
                ctor = [f"    public {cls}({', '.join(params)}) : this(client, {handle})", "    {", "    }", ""]
            prop_lines = []
            for prop, field in props_out.items():
                # Nullable even for a required response field: a facade wrapping an existing handle has no response.
                ptype = T.fields[rs][field][2]
                ptype = ptype if ptype.endswith("?") else ptype + "?"
                prop_lines += [f"    /// <summary>The {field!r} field of the creator's response; null when Rust returned none.</summary>",
                               f"    public {ptype} {pascal(prop)} {{ get; }}", ""]
            L += [summary(doc + f" It owns a Rust {kind} handle: the handle member of every request is filled by the facade and "
                          "Dispose releases it."),
                  f"public sealed partial class {cls} : IDisposable", "{", "    private readonly IshClient client;", "    private int _disposed;", "",
                  f"    /// <summary>Calls Rust operation {op!r} and owns the returned handle.</summary>",
                  *ctor,
                  # Private, so a string second argument (new Sandbox(client, "dir")) cannot silently bind to handle wrapping.
                  f"    private {cls}(IshClient client, string handle)", "    {", "        this.client = Functions.RequireClient(client);", "        Handle = handle;", "    }", "",
                  "    /// <summary>Wraps a handle Rust already issued; Dispose releases it.</summary>",
                  f"    public static {cls} FromHandle(IshClient client, string handle) => new(client, handle);", "",
                  "    /// <summary>The Rust handle id.</summary>", "    public string Handle { get; }", "",
                  "    // The client, for facades that borrow this facade's handle.", "    internal IshClient Client => client;", "", *prop_lines,
                  f"    /// <summary>Releases the Rust handle (operation {cop!r}); later calls are no-ops.</summary>", "    public void Dispose()", "    {",
                  f"        if (Interlocked.Exchange(ref _disposed, 1) == 0) client.{pascal(cop)}(new {crq} {{ {T.fields[crq][k['request_field']][0]} = Handle }});",
                  "    }"]
        taken = {cls, "Handle", "Dispose", "FromHandle", "Client"} | set(cprops.values())
        hk = uk or k
        for m in f["methods"]:
            op = m["op"]
            if op in RUST_INTERNAL:  # Rust-internal operations get no public method, facades included
                continue
            rq, rs = typed[op]
            rf = T.fields[rq]
            required = set(schemas[op]["request_schema"].get("required", []))
            fixed = m.get("fixed", {})
            hf = hk["request_field"] if hk and hk["request_field"] in rf and (uk or op.startswith(hk["owned_prefix"])) else None
            free = [p for p in rf if p != hf and p not in fixed and p not in cprops]
            if not free and not f.get("request_defaults"):  # only constructor members remain: the call may override them, as every SDK's does
                free = [p for p in rf if p in cprops]
            free_required = [p for p in free if p in required]
            res = m["result"]
            if res is None:
                ret = "void"
            elif res == "*":
                ret = rs
            else:
                if rs not in T.fields:
                    raise SystemExit(f"facade {cls}.{m['name']}: response of {op} is not an object record")
                ret = T.fields[rs][res][2]
            name = pascal(m["name"])
            if name in taken:
                raise SystemExit(f"facade {cls}: method {name} collides")
            taken.add(name)
            param = "" if not free else (f"{rq} req" if free_required else f"{rq}? req = null")
            source = f"new {rq}()" if not free else ("req" if free_required else f"(req ?? new {rq}())")
            sets = ({hf: "Handle"} if hf else {}) | {p: literal(rq, p, v) for p, v in fixed.items()}
            if not free:
                sets |= {p: cvalue(T, rq, p, cprops[p]) for p in rf if p in cprops}
            elif any(p in cprops for p in rf):
                # constructor fields fill what the request leaves unset; the request is bound to r first
                source = "r"
                sets |= fill_unset(T, rq, "r", cprops)
            if sets:
                source = (f"new {rq} {{ " + ", ".join(f"{rf[p][0]} = {v}" for p, v in sets.items()) + " }" if not free
                          else f"{source} {with_fields(T, rq, sets)}")
            dsets = {d: f"{'req' if free_required else 'req?'}.{rf[d][0]} ?? defaults?.{rf[d][0]}" for d in defaults if d in rf}
            if dsets and free:
                source = f"{source} {with_fields(T, rq, dsets)}"
            call = f"client.{pascal(op)}({source})"
            handlers = m.get("handlers", [])
            if handlers:
                # facades.json `handlers`: the operation runs through ish_ffi_call_with_handlers (IshClient's host-op method)
                hparams = [f"HostHandler? {ident(camel(h))} = null" for h in handlers]
                params = ", ".join(([param] if param else []) + hparams + ["CancellationToken cancellationToken = default"])
                L += ["", f"    /// <summary>Calls Rust operation {op!r} through ish_ffi_call_with_handlers." + (" The handle member of req is set by the facade." if hf and free else "")
                      + facade_field_note(spec.schemas[op]["response_schema"], res) + " " + ", ".join(ident(camel(h)) for h in handlers)
                      + " (null: not registered, Rust decides) serves the host handler of the same name; cancellationToken reaches Rust's cancellation.</summary>",
                      f"    public {ret} {name}({params})", "    {"]
                if source.startswith("r ") or source == "r":
                    L += [f"        var r = {'req' if free_required else f'req ?? new {rq}()'};"]
                L += ["        var handlers = new HostHandlers();"]
                for h in handlers:
                    L += [f"        if ({ident(camel(h))} is not null) handlers.Add(\"{h}\", {ident(camel(h))});"]
                hcall = f"client.{pascal(op)}({source}, handlers, cancellationToken)"
                L += [f"        {'' if res is None else 'return '}{hcall}" + ("" if res in (None, "*") else f".{T.fields[rs][res][0]}") + ";", "    }"]
                # The asynchronous form: asynchronous handlers, the call on the thread pool.
                ahparams = [f"Func<JsonElement, CancellationToken, ValueTask<object?>>? {ident(camel(h))} = null" for h in handlers]
                aparams = ", ".join(([param] if param else []) + ahparams + ["CancellationToken cancellationToken = default"])
                aret = "Task" if ret == "void" else f"Task<{ret}>"
                L += ["", f"    /// <summary>{name} with asynchronous handlers, on the thread pool; each handler's task is awaited.</summary>",
                      f"    public async {aret} {name}Async({aparams})", "    {"]
                if source.startswith("r ") or source == "r":
                    L += [f"        var r = {'req' if free_required else f'req ?? new {rq}()'};"]
                L += ["        var handlers = new HostHandlers();"]
                for h in handlers:
                    L += [f"        if ({ident(camel(h))} is not null) handlers.Add(\"{h}\", {ident(camel(h))});"]
                acall = f"await client.{pascal(op)}Async({source}, handlers, cancellationToken).ConfigureAwait(false)"
                L += [f"        {'' if res is None else 'return '}" + (f"({acall})" if res not in (None, "*") else acall) + ("" if res in (None, "*") else f".{T.fields[rs][res][0]}") + ";", "    }"]
                # The other two handler forms: a blocking call with asynchronous handlers (the call waits for each task) and
                # an asynchronous call with blocking handlers. The handlers are required here, so a call that omits them
                # binds to the optional-handler forms above.
                fparam = f"{rq} req" if free else ""
                fargs = ", ".join((["req"] if free else []) + [ident(camel(h)) for h in handlers])
                async_t = "Func<JsonElement, CancellationToken, ValueTask<object?>>"
                bridged = ", ".join((["req"] if free else []) + [f"HostHandlers.Bridge({ident(camel(h))})" for h in handlers])
                lifted = ", ".join((["req"] if free else []) + [f"(args, token) => ValueTask.FromResult({ident(camel(h))}(args, token))" for h in handlers])
                bparams = ", ".join(([fparam] if fparam else []) + [f"{async_t} {ident(camel(h))}" for h in handlers] + ["CancellationToken cancellationToken = default"])
                cparams = ", ".join(([fparam] if fparam else []) + [f"HostHandler {ident(camel(h))}" for h in handlers] + ["CancellationToken cancellationToken = default"])
                L += ["", f"    /// <summary>{name} with asynchronous handlers: a handler task still pending ends this blocking call with async_handler_in_sync_call (see HostHandlers.Bridge).</summary>",
                      f"    public {ret} {name}({bparams}) => {name}({bridged}, cancellationToken);",
                      "", f"    /// <summary>{name}Async with blocking handlers.</summary>",
                      f"    public {aret} {name}Async({cparams}) => {name}Async({lifted}, cancellationToken);"]
                continue
            L += ["", f"    /// <summary>Calls Rust operation {op!r}." + (" The handle member of req is set by the facade." if hf and free else "")
                  + facade_field_note(spec.schemas[op]["response_schema"], res) + "</summary>"]
            if source.startswith("r ") or source == "r":
                bind = "req" if free_required else f"req ?? new {rq}()"
                L += [f"    public {ret} {name}({param})", "    {", f"        var r = {bind};",
                      f"        {'' if res is None else 'return '}{call}" + ("" if res in (None, "*") else f".{T.fields[rs][res][0]}") + ";", "    }"]
            else:
                L += [f"    public {ret} {name}({param}) => {call}" + ("" if res in (None, "*") else f".{T.fields[rs][res][0]}") + ";"]
            if "cancellation_token" in spec.schemas[op]["request_schema"].get("properties", {}) and not (source.startswith("r ") or source == "r"):
                # An operation that waits on a Rust cancellation token also gets its asynchronous form (the cancellation
                # token reaches Rust's wait), as every SDK's facade has.
                aparams = ", ".join(([param] if param else []) + ["CancellationToken cancellationToken = default"])
                acall = f"(await client.{pascal(op)}Async({source}, cancellationToken).ConfigureAwait(false))"
                L += ["", summary(f"{name} on the thread pool; cancelling the token ends Rust's wait (stream_cancelled).", "    "),
                      f"    public async Task<{ret}> {name}Async({aparams}) => {acall}" + ("" if res in (None, "*") else f".{T.fields[rs][res][0]}") + ";"]
        for c in f.get("callback_methods", []):
            L += facade_callback_method(T, hc, c, hk, cprops, taken)
        if f.get("graph"):
            L += facade_graph(T, typed, hc, cls, f["graph"], hk, cprops, taken)
        L += ["}", ""]
    return "\n".join(L).rstrip("\n") + "\n"


# --------------------------------------------------------------------------------------
# Host entry points: the typed requests and responses of host-callbacks.json
# --------------------------------------------------------------------------------------

def host_entry_types(T, spec):
    entries = {}
    for fn, entry in sorted(spec.host["entry_points"].items()):
        base = pascal(fn_short(fn))
        req = T.root(base + "Request", entry["request_schema"], "request")
        resp = T.root(base + "Response", entry["response_schema"], "response")
        outlive = entry.get("callbacks_outlive_call")
        entries[fn] = {"req": req, "resp": resp, "until": outlive["until"] if outlive else None, "dispatch": entry.get("dispatch"),
                       "callback": entry["callback"], "base": base, "request_schema": entry["request_schema"]}
    return entries


# --------------------------------------------------------------------------------------
# Workflow graph builder, Condition constructors, step dispatch, storage connector
# --------------------------------------------------------------------------------------


def param_type(T, schema, hint):
    """C# type of a connector or constructor parameter: integers with minimum 0 are ulong (revisions, limits)."""
    t = schema.get("type")
    ts = [t] if isinstance(t, str) else list(t or [])
    nullable = "null" in ts
    kind = next((x for x in ts if x != "null"), None)
    if kind == "integer" and schema.get("minimum") == 0:
        base = "ulong"
    elif kind == "object":
        return "JsonElement"
    else:
        base = T.cs_type(schema, hint)[0]
    return base if base.endswith("?") or not nullable else base + "?"


def gen_unions(T):
    """Opaque type per `oneOf` definition plus one static constructor per closed variant. The constructors are the only
    way to build a value, so an invalid variant (unknown operator, mixed members) cannot be expressed."""
    L = []
    for cname, (defname, definition, defs) in sorted(T.unions.items()):
        T.defs = defs
        L += [summary(f"One of the closed variants of the Rust schema definition {defname!r}. Build it with the static "
                      "constructors; Rust validates and evaluates it."),
              f"[JsonConverter(typeof({cname}JsonConverter))]", f"public sealed class {cname}", "{",
              summary("The JSON value of the predicate.", "    "), "    public object Value { get; }", "", f"    internal {cname}(object value) => Value = value;"]
        for branch in definition["oneOf"]:
            ref = branch["$ref"].removeprefix("#/$defs/")
            variant = defs[ref]
            props, required = variant["properties"], variant.get("required", [])
            disc = next((p for p in props if p in required and isinstance(props[p].get("enum"), list)), None)
            if disc:
                names = [(pascal(v), {disc: v}) for v in props[disc]["enum"]]
                params = [p for p in props if p != disc]
            else:
                if len(required) != 1:
                    raise SystemExit(f"{ref}: a union variant without a discriminator needs exactly one required member")
                names = [(pascal(required[0]), {})]
                params = list(props)
            sig, body, optional = [], [], []
            for p in params:
                ps = props[p]
                if ps.get("type") == "array":
                    sig.append(f"params {T.cs_type(ps['items'], cname + pascal(p))[0]}[] items")
                    body.append((p, "items"))
                elif p in required:
                    sig.append(f"{param_type(T, ps, cname + pascal(p))} {ident(p)}")
                    body.append((p, ident(p)))
                else:
                    ptype = param_type(T, ps, cname + pascal(p))
                    sig.append(f"{ptype if ptype.endswith('?') else ptype + '?'} {ident(p)} = null")
                    optional.append(p)
            for vname, fixed in names:
                if vname == cname:
                    vname += "Of"
                pairs = [(k, lit(v)) for k, v in fixed.items()] + body
                init = ", ".join(f"[{json.dumps(k)}] = {v}" for k, v in pairs)
                L += ["", summary(f"Builds the {ref} variant" + (f" ({disc}={json.dumps(next(iter(fixed.values())))})" if fixed else "") + ".", "    "),
                      f"    public static {cname} {vname}({', '.join(sig)})", "    {",
                      f"        var members = new Dictionary<string, object?> {{ {init} }};"]
                L += [f'        if ({ident(p)} is not null) members["{p}"] = {ident(p)};' for p in optional]
                L += [f"        return new {cname}(members);", "    }"]
        L += ["}", "",
              f"internal sealed class {cname}JsonConverter : JsonConverter<{cname}>", "{",
              f"    public override {cname} Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>",
              "        new(JsonElement.ParseValue(ref reader));", "",
              f"    public override void Write(Utf8JsonWriter writer, {cname} value, JsonSerializerOptions options) =>",
              "        JsonSerializer.Serialize(writer, value.Value, options);", "}", ""]
    return L


def gen_graph_builder(T, entry):
    """Fluent builder for the workflow graph, derived from the properties of the graph definition: a scalar becomes a
    setter, an array of objects an Add<item>, a map of arrays an appending Add<item>, a map of other values a Set<item>.
    Node helpers come from the node's `kind` enum."""
    T.defs = entry["request_schema"]["$defs"]
    graph_ref = entry["request_schema"]["properties"]["graph"]["$ref"]
    graph = T.defs[graph_ref.removeprefix("#/$defs/")]
    gtype = T.ref_type(graph_ref)[0]
    builder = T.unique(gtype + "Builder")
    fields, methods, build = [], [], []
    node_ref = None
    for prop, ps in graph["properties"].items():
        cprop, ct, declared = T.fields[gtype][prop]
        optional = declared.endswith("?")
        t = ps.get("type")
        var = "_" + camel(prop)
        if t == "array" and "$ref" in ps.get("items", {}):
            item = singular(prop)
            node_ref = node_ref or (ps["items"]["$ref"] if prop == "nodes" else None)
            itype = T.ref_type(ps["items"]["$ref"])[0]
            fields.append(f"    private readonly List<{itype}> {var} = [];")
            methods += [summary(f"Appends to {prop}.", "    "), f"    public {builder} Add{pascal(item)}({itype} {ident(item)})", "    {",
                        f"        {var}.Add({ident(item)});", "        return this;", "    }", ""]
            build.append(f"{cprop} = " + (f"{var}.Count == 0 ? null : " if optional else "") + f"{var}.ToArray()")
        elif t == "object" and isinstance(ps.get("additionalProperties"), dict):
            item = singular(prop)
            value = ps["additionalProperties"]
            elem = ct[len("IReadOnlyDictionary<string, "):-1]
            if value.get("type") == "array":
                inner = elem[len("IReadOnlyList<"):-1]
                fields.append(f"    private readonly Dictionary<string, List<{inner}>> {var} = [];")
                methods += [summary(f"Appends targets to {prop}[key].", "    "), f"    public {builder} Add{pascal(item)}(string key, params {inner}[] values)", "    {",
                            f"        if (!{var}.TryGetValue(key, out var list)) {var}[key] = list = [];", "        list.AddRange(values);", "        return this;", "    }", ""]
                build.append(f"{cprop} = " + (f"{var}.Count == 0 ? null : " if optional else "")
                             + f"{var}.ToDictionary(pair => pair.Key, pair => ({elem})pair.Value.ToArray())")
            else:
                fields.append(f"    private readonly Dictionary<string, {elem}> {var} = [];")
                methods += [summary(f"Sets {prop}[key].", "    "), f"    public {builder} Set{pascal(item)}(string key, {elem} value)", "    {",
                            f"        {var}[key] = value;", "        return this;", "    }", ""]
                build.append(f"{cprop} = " + (f"{var}.Count == 0 ? null : " if optional else "") + f"new Dictionary<string, {elem}>({var})")
        else:
            fields.append(f"    private {ct}{'' if ct.endswith('?') else '?'} {var};")
            methods += [summary(f"Sets {prop}.", "    "), f"    public {builder} {pascal(prop)}({ct} value)", "    {", f"        {var} = value;", "        return this;", "    }", ""]
            build.append(f"{cprop} = {var}" + ("" if optional else (' ?? ""' if ct == "string" else " ?? default")))
    L = [summary(f"Assembles a {gtype}. Every method only records data; Rust validates, routes and runs the graph."),
         f"public sealed class {builder}", "{"] + fields + ["", summary("An empty graph definition.", "    "), f"    public {builder}() {{ }}", ""] + methods
    L += [summary("Returns the assembled graph.", "    "), f"    public {gtype} Build() => new()", "    {"]
    L += [f"        {line}," for line in build] + ["    };"]
    if node_ref:
        node = T.defs[node_ref.removeprefix("#/$defs/")]
        ntype = T.ref_type(node_ref)[0]
        props, required = node["properties"], node.get("required", [])
        kind_prop = next(p for p, ps in props.items() if isinstance(ps.get("enum"), list))
        kind_field, kind_type, _ = T.fields[ntype][kind_prop]
        req_params = [p for p in required if p != kind_prop]
        for value in props[kind_prop]["enum"]:
            member = T.enum_members[kind_type][value]
            init = ", ".join([f"{T.fields[ntype][p][0]} = {ident(p)}" for p in req_params] + [f"{kind_field} = {kind_type}.{member}"])
            L += ["", summary(f"Appends a {value} node (AddNode sets its optional members).", "    "),
                  f"    public {builder} Add{pascal(value)}({', '.join(f'string {ident(p)}' for p in req_params)}) => AddNode(new {ntype} {{ {init} }});"]
    L += ["}", "", summary("Options of a workflow step node (Rust's WorkflowStepOptions); an option left null is not sent."),
          "public sealed record WorkflowStepOptions", "{",
          summary("How often Rust may visit the node.", "    "), "    public long? MaxVisits { get; init; }", "",
          summary("Whether the step waits for approval.", "    "), "    public bool? RequiresApproval { get; init; }", "",
          summary("The node whose handler compensates this step.", "    "), "    public string? Compensate { get; init; }", "",
          summary("The state key that receives the step result.", "    "), "    public string? OutputKey { get; init; }", "}", ""]
    return L


def gen_host_entries(T, hc):
    """Step dispatch for the entry points whose callback is dispatched by name."""
    graph = hc["ish_ffi_workflow_graph_run"]
    step = hc["ish_ffi_workflow_callback_step_run"]
    d = graph["dispatch"]
    field = T.fields[graph["req"]][d["registered_field"]][0]
    missing = d["missing_handler_error"].replace("<name>", "{name}")
    run_graph = f"K.Lib.{graph['base']}Completion(payload, user, token, 0)"
    run_step = f"K.Lib.{step['base']}Completion(payload, user, token, 0)"
    run_sequence = "K.Lib.WorkflowSequenceRunCompletion(payload, user, token, 0)"
    session = "Complete(Steps({steps}), cancellationToken, (user, token) => {run})"
    return [
        summary("Serves workflow steps. name is the handler name Rust asked for; input is the step input. The result is JSON-encoded."),
        "public delegate object? StepHandler(string name, JsonElement input);", "",
        summary("Serves workflow steps asynchronously. cancellationToken is the step request's own token: it fires when the call's "
                "token is cancelled or Rust abandons the request."),
        "public delegate ValueTask<object?> AsyncStepHandler(string name, JsonElement input, CancellationToken cancellationToken);", "",
        "public sealed partial class IshClient", "{",
        "    // Serves the completion-mode step requests: a handler is chosen by name, falling back to fallback.",
        "    internal static CompletionHandler Steps(IReadOnlyDictionary<string, AsyncStepHandler>? handlers, AsyncStepHandler? fallback) => async (name, args, token) =>",
        "        IshJson.Text(await ((handlers is not null && handlers.TryGetValue(name, out var named) ? named : fallback)",
        f'            ?? throw new InvalidOperationException($"{missing}"))(name, IshJson.Parse(args), token).ConfigureAwait(false));', "",
        "    private static AsyncStepHandler Lift(StepHandler handler) => (name, input, _) => ValueTask.FromResult(handler(name, input));", "",
        summary(f"Runs a graph (ish_ffi_workflow_graph_run_completion) and serves its steps from handlers (by handler name) and fallback. "
                f"Without a fallback the handler names are sent as {d['registered_field']!r} unless req already sets them, so Rust fails "
                "before running a step nobody can serve. Steps of fan-out nodes run concurrently; handlers must be thread-safe. "
                "Cancelling cancellationToken stops the run in Rust and cancels the token of every step in flight.", "    "),
        f"    public {graph['resp']} WorkflowGraphRunHandlers({graph['req']} req, IReadOnlyDictionary<string, AsyncStepHandler>? handlers, AsyncStepHandler? fallback = null, CancellationToken cancellationToken = default)",
        "    {",
        f"        if (fallback is null && req.{field} is null)",
        f"            req = req with {{ {field} = (handlers?.Keys ?? Enumerable.Empty<string>()).ToArray() }};",
        "        var payload = IshJson.Bytes(req);",
        f"        return Decode<{graph['resp']}>({session.format(run=run_graph, steps='handlers, fallback')});", "    }", "",
        summary("WorkflowGraphRunHandlers with synchronous handlers.", "    "),
        f"    public {graph['resp']} WorkflowGraphRunHandlers({graph['req']} req, IReadOnlyDictionary<string, StepHandler>? handlers, StepHandler? fallback = null, CancellationToken cancellationToken = default) =>",
        "        WorkflowGraphRunHandlers(req, handlers?.ToDictionary(pair => pair.Key, pair => Lift(pair.Value)), fallback is null ? null : Lift(fallback), cancellationToken);", "",
        summary("WorkflowGraphRunHandlers on the thread pool.", "    "),
        f"    public Task<{graph['resp']}> WorkflowGraphRunHandlersAsync({graph['req']} req, IReadOnlyDictionary<string, StepHandler>? handlers, StepHandler? fallback = null, CancellationToken cancellationToken = default) =>",
        "        Task.Run(() => WorkflowGraphRunHandlers(req, handlers, fallback, cancellationToken), CancellationToken.None);", "",
        summary("WorkflowGraphRunHandlers with asynchronous handlers, on the thread pool.", "    "),
        f"    public Task<{graph['resp']}> WorkflowGraphRunHandlersAsync({graph['req']} req, IReadOnlyDictionary<string, AsyncStepHandler>? handlers, AsyncStepHandler? fallback = null, CancellationToken cancellationToken = default) =>",
        "        Task.Run(() => WorkflowGraphRunHandlers(req, handlers, fallback, cancellationToken), CancellationToken.None);", "",
        summary("Runs one durable callback step (ish_ffi_workflow_callback_step_run_completion); execute receives the step input and the "
                "request's token. Cancelling cancellationToken cancels the run in Rust and reaches execute.", "    "),
        f"    public {step['resp']} WorkflowCallbackStepRunHandler({step['req']} req, Func<JsonElement, CancellationToken, ValueTask<object?>> execute, CancellationToken cancellationToken = default)",
        "    {",
        "        HostHandlers.Callable(\"execute\", execute);", "        var payload = IshJson.Bytes(req);",
        f"        return Decode<{step['resp']}>({session.format(run=run_step, steps='null, (_, input, token) => execute(input, token)')});", "    }", "",
        summary("WorkflowCallbackStepRunHandler with an asynchronous execute, on the thread pool.", "    "),
        f"    public Task<{step['resp']}> WorkflowCallbackStepRunHandlerAsync({step['req']} req, Func<JsonElement, CancellationToken, ValueTask<object?>> execute, CancellationToken cancellationToken = default) =>",
        "        Task.Run(() => WorkflowCallbackStepRunHandler(req, execute, cancellationToken), CancellationToken.None);", "",
        summary("Runs one durable callback step; execute receives the step input.", "    "),
        f"    public {step['resp']} WorkflowCallbackStepRunHandler({step['req']} req, Func<JsonElement, object?> execute) =>",
        "        WorkflowCallbackStepRunHandler(req, (input, _) => ValueTask.FromResult(execute(input)));", "",
        summary("WorkflowCallbackStepRunHandler on the thread pool.", "    "),
        f"    public Task<{step['resp']}> WorkflowCallbackStepRunHandlerAsync({step['req']} req, Func<JsonElement, object?> execute) =>",
        "        Task.Run(() => WorkflowCallbackStepRunHandler(req, execute), CancellationToken.None);", "",
        summary("Runs a workflow sequence (ish_ffi_workflow_sequence_run_completion; req is its JSON-encoded request) and serves "
                "each step from handlers (by handler id) and fallback: a step receives the current state and returns the next. "
                "Cancelling cancellationToken stops the run in Rust and cancels the token of the step in flight.", "    "),
        "    public JsonElement WorkflowSequenceRunHandlers(object req, IReadOnlyDictionary<string, AsyncStepHandler>? handlers, AsyncStepHandler? fallback = null, CancellationToken cancellationToken = default)",
        "    {", "        var payload = IshJson.Bytes(req);",
        f"        return {session.format(run=run_sequence, steps='handlers, fallback')};", "    }", "",
        summary("WorkflowSequenceRunHandlers with synchronous handlers.", "    "),
        "    public JsonElement WorkflowSequenceRunHandlers(object req, IReadOnlyDictionary<string, StepHandler>? handlers, StepHandler? fallback = null, CancellationToken cancellationToken = default) =>",
        "        WorkflowSequenceRunHandlers(req, handlers?.ToDictionary(pair => pair.Key, pair => Lift(pair.Value)), fallback is null ? null : Lift(fallback), cancellationToken);", "",
        summary("WorkflowSequenceRunHandlers on the thread pool.", "    "),
        "    public Task<JsonElement> WorkflowSequenceRunHandlersAsync(object req, IReadOnlyDictionary<string, AsyncStepHandler>? handlers, AsyncStepHandler? fallback = null, CancellationToken cancellationToken = default) =>",
        "        Task.Run(() => WorkflowSequenceRunHandlers(req, handlers, fallback, cancellationToken), CancellationToken.None);", "}", ""]




STORAGE_RESULTS = {"record_or_null": "JsonElement?", "record_or_nil": "JsonElement?", "ack": "void", "bool": "bool",
                   "records": "IReadOnlyList<JsonElement>"}
STORAGE_EXTRACT = {"string": "Str(request, {})", "JsonElement": "Value(request, {})", "ulong?": "Unsigned(request, {})",
                   "string?": "OptStr(request, {})", "bool": "Flag(request, {})"}
# Optional storage dispatch rows: the C# capability interface (the method is the dispatch row's).
OPTIONAL_STORAGE = {"query": ("IStorageQuerier", "Query")}
STORAGE_HELPERS = """\
    private static JsonElement Value(JsonElement request, string name) =>
        request.ValueKind == JsonValueKind.Object && request.TryGetProperty(name, out var value) ? value : default;

    private static string? OptStr(JsonElement request, string name) =>
        Value(request, name) is { ValueKind: JsonValueKind.String } value ? value.GetString() : null;

    private static string Str(JsonElement request, string name) => OptStr(request, name) ?? "";

    private static bool Flag(JsonElement request, string name) => Value(request, name).ValueKind == JsonValueKind.True;

    private static ulong? Unsigned(JsonElement request, string name) =>
        Value(request, name) is { ValueKind: JsonValueKind.Number } value && value.TryGetUInt64(out var number) ? number : null;
"""


ASYNC_STORAGE_RESULTS = {"void": "ValueTask"}


def gen_storage(T, spec, hc):
    """The storage connector and workflow step store interfaces, each in a synchronous and an asynchronous form (I<Name>
    and IAsync<Name>, method <Name>Async), the generated dispatch of Rust's storage requests for each, and the opening
    calls (OpenStorageConnector / OpenWorkflowStepStore take either form)."""
    storage = spec.host["callbacks"]["storage"]
    defs = storage["request_schema"]["$defs"]
    branch = {}
    for ref in storage["request_schema"]["oneOf"]:
        d = defs[ref["$ref"].removeprefix("#/$defs/")]
        branch[d["properties"]["op"]["const"]] = d["properties"]
    # Required rows form IStorageConnector; optional rows (the pushdown `query`) form opt-in capability interfaces that,
    # when the connector implements them, make OpenStorageConnector open it without scan_mode.
    typed_rows = [(op, row, [param_type(T, branch[op][a], "Storage" + pascal(a)) for a in row["args"]]) for op, row in storage["dispatch"].items()]
    rows = [r for r in typed_rows if not r[1].get("optional")]
    optional_rows = [(op, row, types, *OPTIONAL_STORAGE.get(op, (f"IStorage{row['method']}", row["method"]))) for op, row, types in typed_rows if row.get("optional")]
    adapter = storage["workflow_adapter_methods"]

    def result_type(result, is_async):
        sync = STORAGE_RESULTS[result]
        return ASYNC_STORAGE_RESULTS.get(sync, f"ValueTask<{sync}>") if is_async else sync

    def iface(name, is_async):
        return name.replace("IStorage", "IAsyncStorage").replace("IWorkflow", "IAsyncWorkflow") if is_async else name

    def signature(row, types, is_async, method=None):
        params = ", ".join(f"{t} {ident(a)}" for a, t in zip(row["args"], types))
        return f"    {result_type(row['result'], is_async)} {(method or row['method']) + ('Async' if is_async else '')}({params});"

    def answer(result, call, pad, is_async):
        call = f"await {call}.ConfigureAwait(false)" if is_async else call
        if result == "ack":
            return [f"{pad}{call};", f"{pad}return null;"]
        if result == "records":
            return [f"{pad}return {call} ?? Array.Empty<JsonElement>();"]
        return [f"{pad}return {call};"]

    L = []
    for is_async in (False, True):
        form = "asynchronous" if is_async else "synchronous"
        L += [summary("The host side of a Rust persistence handle (" + form + " form): flat JSON records addressed by collection and key. "
                      "PutIf must be an atomic compare-and-swap on the record's integer \"revision\" (a null expectedRevision means the "
                      "record must not exist). Unless the connector also implements " + " / ".join(iface(o[3], is_async) for o in optional_rows)
                      + ", Rust applies filters, ordering and limits to what Scan returns."),
              f"public interface {iface('IStorageConnector', is_async)}", "{"]
        L += [signature(row, types, is_async) for _, row, types in rows] + ["}", ""]
        for op, row, types, name, method in optional_rows:
            L += [summary(f"Optional {iface('IStorageConnector', is_async)} capability: a connector that also implements it is opened without "
                          f"scan_mode, so Rust sends op {op!r} and {method} applies the filters (dotted field path to expected value; all must "
                          "match), ordering and limit itself instead of Rust scanning the whole collection."),
                  f"public interface {iface(name, is_async)}", "{", signature(row, types, is_async, method), "}", ""]
        L += [summary(f'Serves durable workflow step persistence (requests with op "workflow_adapter"), {form} form; it supplies storage, never policy.'),
              f"public interface {iface('IWorkflowStepStore', is_async)}", "{"]
        L += [f"    {result_type(row['result'], is_async)} {row['method'] + ('Async' if is_async else '')}(JsonElement request);" for row in adapter.values()] + ["}", ""]

    entry = hc["ish_ffi_persistence_open_connector"]
    req, base = entry["req"], entry["base"]
    scan = T.fields[req]["scan_mode"][0]
    cquery, cscan = T.fields[req]["connector_query"][0], T.fields[req]["connector_scan"][0]
    adapter_flag = T.fields[req]["workflow_adapter"][0]
    L += ["public sealed partial class IshClient", "{"]
    for is_async in (False, True):
        suffix = "Async" if is_async else ""
        con, steps_t = iface("IStorageConnector", is_async), iface("IWorkflowStepStore", is_async)
        ret = "Func<JsonElement, ValueTask<object?>>" if is_async else "Func<JsonElement, object?>"
        L += [f"    // Dispatches Rust's storage requests to a connector or a workflow step store ({'asynchronous' if is_async else 'synchronous'} form).",
              f"    private static {ret} StorageHandler{suffix}({con}? connector, {steps_t}? steps) => {'async ' if is_async else ''}request =>", "    {",
              '        switch (Str(request, "op"))', "        {"]
        for op, row, types in rows:
            args = ", ".join(STORAGE_EXTRACT[t].format(json.dumps(a)) for a, t in zip(row["args"], types))
            L.append(f"            case {json.dumps(op)}:")
            L += answer(row["result"], f"connector!.{row['method']}{suffix}({args})", "                ", is_async)
        for op, row, types, name, method in optional_rows:
            args = ", ".join(STORAGE_EXTRACT[t].format(json.dumps(a)) for a, t in zip(row["args"], types))
            cap = iface(name, is_async)
            L.append(f"            case {json.dumps(op)}:")
            L += answer(row["result"], f"(connector as {cap} ?? throw new InvalidOperationException(\"the connector does not implement {cap}\")).{method}{suffix}({args})", "                ", is_async)
        L += ['            case "workflow_adapter":',
              f'                if (steps is null) throw new InvalidOperationException("no {steps_t} is registered for this handle");',
              '                var arguments = Value(request, "arguments");', '                switch (Str(request, "method"))', "                {"]
        for method, row in adapter.items():
            L.append(f"                    case {json.dumps(method)}:")
            L += answer(row["result"], f"steps.{row['method']}{suffix}(arguments)", "                        ", is_async)
        L += ["                }", '                throw new InvalidOperationException($"unknown workflow persistence callback \'{Str(request, "method")}\'");',
              "        }", '        throw new InvalidOperationException($"unknown storage connector operation \'{Str(request, "op")}\'");', "    };", ""]
    L += STORAGE_HELPERS.splitlines() + [""]
    for is_async in (False, True):
        con, steps_t = iface("IStorageConnector", is_async), iface("IWorkflowStepStore", is_async)
        handler = "StorageHandlerAsync" if is_async else "Lift(StorageHandler"
        close = "" if is_async else ")"
        L += [summary("Opens a Rust persistence handle backed by a host connector (ish_ffi_persistence_open_connector_completion). A connector that "
                      f"implements only {con} (or a request with " + scan + " = true) is opened in scan mode: Rust applies filters, "
                      "ordering and limits to what Scan returns. A connector that also implements " + " / ".join(iface(o[3], is_async) for o in optional_rows)
                      + " gets the filters, ordering and limit pushed down. Disposing the returned store releases the connector.", "    "),
              f"    public PersistenceStore OpenStorageConnector({req} req, {con} connector)", "    {",
              "        AgentRules.Required(nameof(req), req);",
              "        AgentRules.Required(nameof(connector), connector);",
              "        // The methods the connector implements are host facts; Rust decides between pushdown and scan mode.",
              f"        return OpenConnector(req with {{ {cquery} = connector is {iface(optional_rows[0][3], is_async)}, {cscan} = true }}, {handler}(connector, null){close});",
              "    }", "",
              summary(f"Registers an {steps_t} as a handle for ish_ffi_workflow_callback_step_run.", "    "),
              f"    public PersistenceStore OpenWorkflowStepStore({steps_t} steps)", "    {",
              "        AgentRules.Required(nameof(steps), steps);",
              f"        return OpenConnector(new {req} {{ {adapter_flag} = true }}, {handler}(null, steps){close});",
              "    }", ""]
    L += ["    private static Func<JsonElement, ValueTask<object?>> Lift(Func<JsonElement, object?> storage) => request => ValueTask.FromResult(storage(request));", "",
          f"    // Opens a connector handle ({base}Completion): Rust sends each storage request until it drops the handle.",
          f"    private PersistenceStore OpenConnector({req} req, Func<JsonElement, ValueTask<object?>> storage)", "    {",
          "        var payload = IshJson.Bytes(req);",
          f"        return PersistenceStore.FromHandle(this, Retain<{entry['resp']}>(async (_, args, _) => IshJson.Text(await storage(IshJson.Parse(args)).ConfigureAwait(false)),",
          f"            user => K.Lib.{base}Completion(payload, user, 0)).Handle);", "    }", "}", ""]
    return L


def gen_workflow_file(T, spec, hc):
    storage = gen_storage(T, spec, hc)
    body = gen_unions(T) + gen_graph_builder(T, spec.host["entry_points"]["ish_ffi_workflow_graph_run"]) + gen_host_entries(T, hc) + storage
    head = HEAD + ["using System.Text.Json;", "using System.Text.Json.Serialization;", f"using {NS}.Kernel;", "", f"namespace {NS};", "",
                   "// Generated from crates/ish-core/schemas/host-callbacks.json and the workflow graph schema of operation-schemas.json.", ""]
    return "\n".join(head + body).rstrip("\n") + "\n"


# --------------------------------------------------------------------------------------
# Typed errors, from crates/ish-core/schemas/error-codes.json (Spec.error_types)
# --------------------------------------------------------------------------------------

# (C# type, IshException reader) of a detail member by its JSON Schema type; anything else is a JsonElement?.
DETAIL_TYPES = {"string": ("string?", "DetailText"), "integer": ("long?", "DetailInteger"), "number": ("double?", "DetailNumber"),
                "boolean": ("bool?", "DetailBoolean")}
# Members of Exception and IshException a detail member must not hide: those detail members get a "Detail" prefix.
EXCEPTION_MEMBERS = {"Message", "Data", "Source", "HelpLink", "HResult", "StackTrace", "TargetSite", "InnerException", "Code", "Details",
                     "ResponseJson", "GetType", "ToString"}
def detail_member(name: str) -> str:
    member = pascal(name)
    return "Detail" + member if member in EXCEPTION_MEMBERS else member


def detail_property(name, schema):
    """A read-only property over one details member of the error envelope."""
    t = schema.get("type")
    kind = next((x for x in ([t] if isinstance(t, str) else list(t or [])) if x != "null"), None)
    ctype, reader = DETAIL_TYPES.get(kind, ("JsonElement?", "Detail"))
    doc = schema.get("description") or f"The error's details.{name} member (absent: null)."
    return f'{summary(doc, "    ")}\n    public {ctype} {detail_member(name)} => {reader}("{name}");'


def gen_errors(spec, message_expr):
    """One IshException subclass per canonical SurfaceSpec error type, and the factory that picks it by the envelope's code."""
    L = HEAD + ["using System.Text.Json;", "", f"namespace {NS};", "",
                "// Generated from sdks/generator/surface/surface.json + crates/ish-core/schemas/error-codes.json: one exception per error type, chosen by the failed envelope's code.", ""]
    arms = []
    for rec in spec.surface.error_records:
        cls = rec.native_name("csharp")
        codes = list(rec.codes)
        doc = rec.description or f"The typed error of the code{'s' if len(codes) > 1 else ''} {', '.join(codes)}."
        L += [summary(doc), f"public sealed class {cls} : IshException", "{",
              "    // The envelope codes this type stands for; a host-constructed error carries the first.",
              f"    internal static readonly IReadOnlyList<string> Codes = [{', '.join(json.dumps(c) for c in codes)}];", "",
              f"    internal {cls}(string? message, string? responseJson, Exception? innerException, JsonElement envelope)",
              "        : base(message, responseJson, innerException, envelope)", "    {", "    }", "",
              summary(f"Creates the error a host raises (from a tool, step or handler): code {codes[0]}, details (any JSON value, "
                      "serialized), and the host exception that caused it. The kernel reports code and details to Rust.", "    "),
              f"    public {cls}(string message, object? details = null, Exception? cause = null)",
              "        : base(message, null, cause, Codes[0], details)", "    {", "    }", ""]
        for name, schema in rec.details.items():
            L += [detail_property(name, schema), ""]
        L[-1:] = ["}", ""]
        arms.append(f"            {' or '.join(json.dumps(c) for c in codes)} => new {cls}(message, responseJson, innerException, envelope),")
    L += ["public partial class IshException", "{",
          "    // The typed exception of a failed envelope's code; a code with no type is an IshException. The message is Rust's error text.",
          "    internal static IshException FromEnvelope(JsonElement envelope, string responseJson, Exception? innerException)", "    {",
          f"        var message = {message_expr};", '        return MemberText(envelope, "code") switch', "        {"]
    L += arms + ["            _ => new IshException(message, responseJson, innerException, envelope),", "        };", "    }", "}", ""]
    return "\n".join(L)


def render(spec):
    unknown = set(spec.kinds) - CALLBACK_SEMANTICS
    if unknown:
        raise SystemExit(f"callback kinds with no declared semantics: {sorted(unknown)}")
    files = {"native/NativeLoader.g.cs": native_library.csharp(HEAD[0].rstrip()), "Ish.Harness.csproj": CSPROJ}
    T = Types()
    T.reserved = {"IshClient", "IshException", "IshJson", "Ops", "Callbacks", "StepHandler", "IStorageConnector", "IWorkflowStepStore", "IAsyncStorageConnector", "IAsyncWorkflowStepStore",
                  "Registry", "Kernel", "Native", "HostHandler", "HostHandlers", "McpServer", "A2ARouter", "ACPServer", "ACPAgentRunner"} | {t + "Exception" for t in spec.error_types} | set(spec.facades["facades"]) | set(csharp_agent.HOST_NAMES) | set(csharp_fleet.HOST_NAMES)
    methods, consts, typed = gen_ops(spec, T)
    files["ish/Handles.g.cs"] = gen_handles(spec, typed, T)
    hc = host_entry_types(T, spec)
    for vname, vschema in surface_value_types().items():
        T.root(vname, vschema, "response")

    files["ish/Runtime.g.cs"] = RUNTIME_CS.format(banner=BANNER, ns=NS, json_max_depth=spec.ops_doc["json_max_depth"])
    cs_types = {"string": "string?", "json.RawMessage": "JsonElement?"}
    error_props, reads, assigns, message_expr = [], [], [], None
    for key, name, go_type in ENVELOPE_ERROR_FIELDS:
        if name == "Message":
            message_expr = f'MemberText(envelope, "{key}")'
            continue
        ct = cs_types[go_type]
        error_props.append(f'    /// <summary>The envelope\'s "{key}" member.</summary>\n    public {ct} {name} {{ get; init; }}')
        assigns.append(f"{name} = " + (f'MemberText(envelope, "{key}")' if ct == "string?" else f'Member(envelope, "{key}")'))
    callback_props = "\n\n".join(detail_property(name, schema) for name, schema in spec.error_codes["callback_details"].items())
    files["ish/Client.g.cs"] = CLIENT_CS.format(
        banner=BANNER, ns=NS, abi_minor=spec.ops_doc["abi_version"]["minor"], error_props="\n\n".join(error_props),
        envelope_init="; ".join(assigns), callback_props=callback_props, close_op=HANDLE_CLOSE_OP, close_pn=pascal(HANDLE_CLOSE_OP))
    files["ish/Errors.g.cs"] = gen_errors(spec, message_expr)
    ops = HEAD + [f"namespace {NS};", "", summary("Operation names exposed by the Rust core ABI."), "internal static class Ops", "{"]
    ops += [f'    public const string {n} = "{o}";' for n, o in consts]
    ops += ["", "    /// <summary>Every Rust ABI operation.</summary>", "    public static readonly IReadOnlyList<string> All =", "    ["]
    ops += [f"        {n}," for n, _ in consts] + ["    ];", "}", ""]
    files["ish/OpNames.g.cs"] = "\n".join(ops)
    files["ish/Ops.g.cs"] = "\n".join(HEAD + ["using System.Text.Json;", "", f"namespace {NS};", "", "public sealed partial class IshClient", "{"] + methods).rstrip("\n") + "\n}\n"
    reg = HEAD + ["using System.Text.Json;", "", f"namespace {NS};", "", summary("The request and response type of every operation an SDK exposes (rust_internal operations have none)."),
                  "public static class Registry", "{", "    /// <summary>Operation name to request record.</summary>",
                  "    public static readonly IReadOnlyDictionary<string, Type> RequestTypes = new Dictionary<string, Type>", "    {"]
    reg += [f'        ["{op}"] = typeof({rq}),' for op, (rq, _) in sorted(typed.items()) if op not in RUST_INTERNAL]
    reg += ["    };", "", "    /// <summary>Operation name to response type (JsonElement when the schema is not a JSON object).</summary>",
            "    public static readonly IReadOnlyDictionary<string, Type> ResponseTypes = new Dictionary<string, Type>", "    {"]
    reg += [f'        ["{op}"] = typeof({rs}),' for op, (_, rs) in sorted(typed.items()) if op not in RUST_INTERNAL] + ["    };", "}", ""]
    files["ish/Registry.g.cs"] = "\n".join(reg)
    files["ish/Facades.g.cs"] = gen_facades(spec, typed, T, hc)
    files["ish/Functions.g.cs"] = gen_functions(spec, typed, T)
    files["ish/Sandboxes.g.cs"] = sandboxes.csharp(spec, BANNER)
    files["ish/ModuleItems.g.cs"] = module_items.csharp(spec, BANNER, NS)
    files["ish/Runner.g.cs"] = runner.csharp(spec, BANNER)
    files["ish/Streams.g.cs"] = streams.csharp(BANNER)
    files["ish/HostEntries.g.cs"] = csharp_host.render_entries(T, hc)
    files["ish/Host.g.cs"] = csharp_host.render(spec, T, typed, hc).rstrip("\n") + "\n"
    files["ish/Workflow.g.cs"] = gen_workflow_file(T, spec, hc)
    files.update(csharp_agent.render(spec, spec.schemas["agent.run"]["request_schema"], spec.host))
    files.update(csharp_fleet.render(spec))
    # last: emitting the entry points and the workflow file may add types
    files["ish/Types.g.cs"] = "\n".join(HEAD + ["using System.Text.Json;", "using System.Text.Json.Serialization;", "", f"namespace {NS};", ""] + T.out)
    # last: NativeLib binds only what the other files and the hand-written kernel call
    kernel = [p.read_text(encoding="utf-8") for p in sorted((OUT / "kernel").glob("*.cs"))]
    files["native/NativeLib.g.cs"] = gen_native(spec, native_uses(list(files.values()) + kernel))
    return files
