"""C# emitter: the whole C# SDK (sdks/csharp) from the one SDK description (sdks/generator/describe/api.json).

Nothing in the SDK is hand-written: the native-library loader and the raw FFI binding are generated from sdks/c/include/ish.h and
the description's `library` rules; the runtime text in emit/csharp/Runtime.cs is the C# form of the description's runtime section (JSON
codec, completion session, cancellation bridge); types, errors, handlers, the client, the facades and the agent entry points follow the
description exactly as the Rust reference emitter (emit/rust.py) does. Python stdlib only.
"""

from __future__ import annotations

import json
from pathlib import Path

from csharp_classes import AgentMixin, ClassesMixin
from csharp_native import native_cs, nl as native_library
from csharp_util import BANNER, camel, const_name, doc, lit, member, pascal, tpl

HERE = Path(__file__).resolve().parent

SIMPLE = {"string": "string", "integer": "long", "number": "double", "boolean": "bool", "json": "object", "bytes": "byte[]", "json_object": "JsonObject"}
DETAIL_X = {"bytes": "byte[]", "json_object": "JsonObject"}
ERROR_SUFFIX = "Error"
DETAIL_KINDS = {"string": "string", "integer": "long", "number": "double", "boolean": "bool",
                "object": "IReadOnlyDictionary<string, JsonElement>", "array": "IReadOnlyList<JsonElement>"}
TOOL_TABLES = """
    /// <summary>A route serving every callback name from a table of handlers (a name not in the table is not registered).</summary>
    internal static Route Table(IReadOnlyDictionary<string, ToolHandler> map)
    {
        var table = new Dictionary<string, ToolHandler>(map);
        return (name, args, cancel, id) => Pick(table, "name", "handler", new { name }, args, cancel);
    }

    /// <summary>A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments.</summary>
    internal static Route Selected(IReadOnlyDictionary<string, ToolHandler> map, string field, string subject)
    {
        var table = new Dictionary<string, ToolHandler>(map);
        return (name, args, cancel, id) => Pick(table, field, subject, args, args, cancel);
    }

    private static Pending Pick(Dictionary<string, ToolHandler> table, string field, string subject, object named, JsonElement args, Cancellation cancel)
    {
        var key = Runtime.OpenEnvelope(Ish.Harness.Native.Library.UnionVariant("HostSelected", Codec.Encode(new { field, subject, names = table.Keys, arguments = named }))).GetProperty("name").GetString()!;
        var handler = table[key];
        return new Pending(handler._isAsync, () => handler.Work(key, args, cancel));
    }
"""
USINGS = "#nullable enable\n\nusing System.Text.Json;\nusing System.Text.Json.Nodes;\nusing System.Text.Json.Serialization;\n\n"


# The host failures the SDK words itself from the catalogue (targets/native_library.py PRELOAD_CODES): the lookup's, raised before the library is
# loaded, and the two a library cannot word about itself; every other host failure is built by Rust (ish_ffi_host_error).
LOADER_CODES = native_library.PRELOAD_CODES


class Emitter(ClassesMixin, AgentMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]
        self.ops = d["operations"]
        self.classes = d["classes"]
        self.top = set(d["namespaces"]["top"])
        self.unions: dict[str, str] = {}
        for n, t in self.T.items():
            if t["kind"] == "union":
                for v in t["variants"]:
                    if v in self.unions:
                        raise SystemExit(f"{v} is a variant of two unions")
                    self.unions[v] = n
        public = set(self.T) | set(self.classes)
        for reserved in ("Session", "Route", "Library", "Runtime", "Codec", "Errors", "NativeToken", "HandleCell", "Prepared", "Pending", "TaskLink", "FloatConverter", "UnionConverter",
                         "OpenEnumConverter", "IshException", "AgentHandlers", "ModelChunks", "Dispatch", "Core", "Types", "Errors"):
            if reserved in public and not (reserved == "ModelChunks"):
                raise SystemExit(f"description type {reserved} collides with an SDK runtime type")

    # ---- type references ----
    def qn(self, name: str) -> str:
        """The fully qualified C# name of a data type or a class (so a class and a data type of the same name never collide)."""
        if name in self.classes or name in self.top:
            return f"Ish.Harness.{name}"
        return f"Ish.Harness.Types.{name}"

    def visible(self, name: str) -> bool:
        return self.T[name].get("public", True) if name in self.T else not self.classes[name].get("internal", False)

    def cs(self, t: dict) -> str:
        """The C# type of a wire type as the public API spells it (a JSON value is `object`)."""
        k = t["k"]
        if k in SIMPLE:
            return SIMPLE[k]
        if k == "list":
            return f"IReadOnlyList<{self.cs(t['of'])}>"
        if k == "map":
            return f"IReadOnlyDictionary<string, {self.cs(t['of'])}>"
        if k == "chunk_sink":
            return "ModelChunks"
        if k == "class":
            return self.qn(t["name"])
        return self.qn(t["name"])

    def cs_wire(self, t: dict) -> str:
        """The C# type of a value the internal handler layer carries (a JSON value is a JsonElement)."""
        return "JsonElement" if t["k"] == "json" else self.cs(t)

    def resp_ty(self, name: str | None) -> str:
        return self.qn(name) if name else "JsonElement"

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(C# type, optional) of a struct member. A member is non-optional exactly when api.json says its `render` is `required`."""
        if f.get("render") == "required" and not f.get("host"):
            return self.member_ty(f), False
        return self.member_ty(f) + "?", True

    def member_ty(self, f: dict) -> str:
        """The public C# type of a member: a class for an object member, a function type for a host member, else the wire type."""
        if f.get("handle"):
            h = f["handle"]
            return f"IReadOnlyList<{self.qn(h['class'])}>" if h.get("list") else self.qn(h["class"])
        if f.get("host"):
            return self.host_ty(f["host"])
        return self.cs(f["type"])

    # ---- types ----
    def types_cs(self) -> dict[str, str]:
        """Two files: the data types of the `types` namespace and the data types exported at the top level."""
        inner, outer = [BANNER, USINGS, "namespace Ish.Harness.Types;\n\n"], [BANNER, USINGS, "namespace Ish.Harness;\n\n"]
        for name in sorted(self.T):
            t = self.T[name]
            text = {"enum": self.enum_cs, "struct": self.struct_cs, "union": self.union_cs}[t["kind"]](t)
            (outer if name in self.top else inner).append(text)
        return {"ish/Types.g.cs": "".join(inner), "ish/TopTypes.g.cs": "".join(outer), "ish/WireOnly.g.cs": self.wire_only_cs()}

    def wire_only_cs(self) -> str:
        """The members the SDK fills (`render: "filled"`: a handle, the registered handlers) are internal, in no printed or serialised form of a value:
        this table (type, wire key, read, write) is how the codec writes them to Rust and reads them back.
        The key `Extra` is the unknown members of a value only Rust sends: kept so it round-trips, no member of the signature."""
        rows, names = [], []
        for name in sorted(self.T):
            t = self.T[name]
            if t["kind"] in ("struct", "union"):
                names.append(f"        [typeof({self.qn(name)})] = {lit(name)},\n")
            if t["kind"] != "struct":
                continue
            entries = []
            for f in t["fields"]:
                if f.get("render") != "filled":
                    continue
                ty, _ = self.field_ty(t, f)
                ty = ty.rstrip("?")
                q, member_name = self.qn(name), member(f["name"], name)
                entries.append(f"({lit(f['key'])}, typeof({ty}), value => (({q})value).{member_name}, (value, member) => (({q})value).{member_name} = ({ty}?)member)")
            if t.get("extra") == "keep" and not t.get("union_member"):
                entries.append(f"(\"Extra\", typeof(Dictionary<string, JsonElement>), value => (({self.qn(name)})value).Extra, (value, member) => (({self.qn(name)})value).Extra = (Dictionary<string, JsonElement>)member!)")
            if entries:
                rows.append(f"        [typeof({self.qn(name)})] = [{', '.join(entries)}],\n")
        return (BANNER + "#nullable enable\n\nusing System.Text.Json;\n\nnamespace Ish.Harness;\n\n"
                "/// <summary>The members the SDK fills (a handle, the registered handlers): the codec's table of them by type.</summary>\n"
                "internal static class WireOnly\n{\n"
                "    internal static readonly IReadOnlyDictionary<Type, string> Names = new Dictionary<Type, string>\n    {\n" + "".join(names) + "    };\n\n"
                "    internal static readonly IReadOnlyDictionary<Type, (string Key, Type Type, Func<object, object?> Get, Action<object, object?> Set)[]> Members =\n"
                "        new Dictionary<Type, (string Key, Type Type, Func<object, object?> Get, Action<object, object?> Set)[]>\n    {\n" + "".join(rows) + "    };\n}\n")

    def public_types(self) -> set[str]:
        """The data types the public API names: those the description marks public and every type they reach (a public type cannot name an internal one)."""
        if not hasattr(self, "_public"):
            seen = {n for n, t in self.T.items() if t.get("public", True)}
            todo = list(seen)

            def refs(t: dict) -> list[str]:
                if t["k"] == "type":
                    return [t["name"]]
                return refs(t["of"]) if t["k"] in ("list", "map") else []

            while todo:
                t = self.T[todo.pop()]
                names = [v for v in t.get("variants", [])] + [r for f in t.get("fields", []) for r in refs(f["type"])]
                for n in names:
                    if n not in seen:
                        seen.add(n)
                        todo.append(n)
            self._public = seen
        return self._public

    def vis(self, name: str) -> str:
        return "public" if name in self.public_types() else "internal"

    def enum_cs(self, t: dict) -> str:
        n = t["name"]
        v = self.vis(n)
        seen: set[str] = set()
        consts = "".join(f"    public static readonly {n} {const_name(x['name'], n, seen)} = new({lit(x['value'])});\n\n" for x in t["values"])
        return (doc(t["doc"]) + f"[JsonConverter(typeof(OpenEnumConverter<{n}>))]\n{v} readonly struct {n} : IEquatable<{n}>\n{{\n"
                f"    /// <summary>An open enum value: any string is carried to Rust, which validates it.</summary>\n    public {n}(string value)\n    {{\n        Value = value;\n    }}\n\n"
                f"    /// <summary>The value as text.</summary>\n    public string Value {{ get; }}\n\n{consts}"
                f"    public bool Equals({n} other) => string.Equals(Value, other.Value, StringComparison.Ordinal);\n\n"
                f"    public override bool Equals(object? obj) => obj is {n} other && Equals(other);\n\n"
                f"    public override int GetHashCode() => HashCode.Combine(Value);\n\n"
                f"    public override string ToString() => Value ?? string.Empty;\n\n"
                f"    public static bool operator ==({n} left, {n} right) => left.Equals(right);\n\n"
                f"    public static bool operator !=({n} left, {n} right) => !left.Equals(right);\n\n"
                f"    /// <summary>Any string is an enum value, so a text can be written where this type is expected.</summary>\n    public static implicit operator {n}(string value) => new(value);\n}}\n\n")

    def struct_cs(self, t: dict) -> str:
        n = t["name"]
        v = self.vis(n)
        union = self.unions.get(n)
        lines = [doc(t["doc"])]
        if t.get("union_member"):
            lines.append("[JsonUnmappedMemberHandling(JsonUnmappedMemberHandling.Disallow)]\n")
        lines.append(f"{v} sealed record {n}{' : ' + self.qn(union) if union else ''}\n{{\n")
        names: set[str] = set()
        for f in t["fields"]:
            ty, optional = self.field_ty(t, f)
            name = member(f["name"], n)
            if name in names:
                raise SystemExit(f"{n} has two members named {name}")
            names.add(name)
            if f.get("host"):
                lines.append(doc(f["doc"], "    ") + f"    [JsonIgnore]\n    public {ty} {name} {{ get; set; }}\n\n")
                continue
            lines.append(doc(f["doc"], "    "))
            ft = f["type"]
            if ft["k"] == "type" and self.T[ft["name"]].get("string_shorthand"):
                lines.append(f"    [JsonConverter(typeof({self.qn(ft['name'])}Shorthand))]\n")
            elif ft["k"] in ("list", "map") and ft["of"]["k"] == "type" and self.T[ft["of"]["name"]].get("string_shorthand"):
                raise SystemExit(f"{n}.{f['key']}: a string shorthand inside a list or map is not supported")
            if f.get("render") != "filled" and ft["k"] == "class":
                lines.append(f"    [JsonConverter(typeof(HandleConverter<{self.qn(ft['name'])}>))]\n")
            elif f.get("render") != "filled" and ft["k"] == "list" and ft["of"]["k"] == "class":
                lines.append(f"    [JsonConverter(typeof(HandleListConverter<{self.qn(ft['of']['name'])}>))]\n")
            if f.get("null_sent"):
                # a required any-JSON member: always sent, null as JSON null (runtime.json json_codec)
                lines.append("    [JsonIgnore(Condition = JsonIgnoreCondition.Never)]\n")
            if f.get("empty_unset"):
                # a plain text member: the empty string is not set and never sent (runtime.json json_codec)
                lines.append("    [EmptyUnset]\n")
            lines.append(f"    [JsonPropertyName({lit(f['key'])})]\n")
            if f.get("render") == "filled":
                # filled by the SDK from the object's handle or the registered functions: part of the wire form, not of the caller-facing type
                lines.append(f"    internal {ty} {name} {{ get; set; }}\n\n")
                continue
            lines.append(f"    public {ty} {name} {{ get; set; }}{'' if optional or ft['k'] in ('integer', 'number', 'boolean') else ' = default!;'}\n\n")
        if t.get("extra") and not t.get("union_member"):
            if "Extra" in names:
                raise SystemExit(f"{n} has a member named Extra")
            if t["extra"] == "send":
                lines.append("    /// <summary>Members the schema does not declare, sent as given in the request's `extra` member (Rust writes them beside the known members and refuses a collision).</summary>\n    [JsonPropertyName(\"extra\")]\n    public Dictionary<string, JsonElement>? Extra { get; set; }\n\n")
                lines.append("    /// <summary>The names the type lacks, read from JSON: written back beside the members, where Rust refuses them.</summary>\n    [JsonExtensionData, JsonInclude]\n    internal Dictionary<string, JsonElement>? Unknown { get; set; }\n\n")
            else:
                # an answer's unknown members are kept so the value round-trips, but they are no member of the signature
                lines.append("    internal Dictionary<string, JsonElement> Extra { get; set; } = new();\n\n")
        if t.get("string_shorthand"):
            f = next(x for x in t["fields"] if x["key"] == t["string_shorthand"])
            lines.append(f"    /// <summary>The value naming only its `{f['key']}` (the schema's string shorthand): Rust resolves the rest.</summary>\n"
                         f"    public static {n} From{pascal(f['name'])}(string value) => new() {{ {member(f['name'], n)} = value }};\n\n")
        if t.get("secret_extra") or any(f.get("secret") for f in t["fields"]):
            lines.append(self.redacted_text(t))
        text = "".join(lines).rstrip("\n") + "\n}\n\n"
        if t.get("string_shorthand"):
            f = next(x for x in t["fields"] if x["key"] == t["string_shorthand"])
            text += (f"/// <summary>Reads a string as the value naming only its `{f['key']}`, any other JSON as the value itself.</summary>\n"
                     f"internal sealed class {n}Shorthand : JsonConverter<{n}>\n{{\n"
                     f"    public override {n}? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>\n"
                     f"        Codec.Shorthand<{n}>(ref reader, options, \"{f['key']}\");\n\n"
                     f"    public override void Write(Utf8JsonWriter writer, {n} value, JsonSerializerOptions options) => JsonSerializer.Serialize(writer, value, options);\n}}\n\n")
        return text

    def redacted_text(self, t: dict) -> str:
        """The record's `ToString`: every public member by name, a secret one without its values (runtime.json debug_text)."""
        n = t["name"]
        rows = []
        for f in t["fields"]:
            if f.get("render") != "filled":
                name = member(f["name"], n)
                value = f"global::Ish.Harness.Redacted.Text({name}, \"{'DebugText' if f.get('pairs') else 'DebugValues'}\")" if f.get("secret") else name
                rows.append(f"{name} = {{({value})}}")
        if t.get("secret_extra"):
            rows.append('Extra = {(global::Ish.Harness.Redacted.Text(Extra, "DebugValues"))}')
        members = ", ".join(rows)
        return (f"    /// <summary>The members by name; a secret member shows its names and never a value.</summary>\n"
                f'    public override string ToString() => $"{n} {{{{ {members} }}}}";\n\n')

    def union_cs(self, t: dict) -> str:
        n = t["name"]
        v = self.vis(n)
        arms = "".join(f"        [{lit(x)}] = (root, options) => root.Deserialize<{self.qn(x)}>(options),\n" for x in t["variants"])
        converter = (f"internal sealed class {n}Converter : UnionConverter<{n}>\n{{\n"
                     f"    private static readonly IReadOnlyDictionary<string, Func<JsonElement, JsonSerializerOptions, {n}?>> Table = new Dictionary<string, Func<JsonElement, JsonSerializerOptions, {n}?>>\n    {{\n"
                     f"{arms}"
                     f"    }};\n\n"
                     f"    protected override string Union => {lit(n)};\n\n"
                     f"    protected override IReadOnlyDictionary<string, Func<JsonElement, JsonSerializerOptions, {n}?>> Variants => Table;\n}}\n\n")
        return doc(t["doc"]) + f"[JsonConverter(typeof({n}Converter))]\n{v} abstract record {n};\n\n" + converter

    # ---- errors ----
    def errors_cs(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        details_records, exceptions, arms = [], [], []
        for c, v in classes.items():
            first = v["default_code"]
            cls = c + ERROR_SUFFIX
            for code in v["codes"]:
                arms.append(f"        [{lit(code)}] = (code, message, details, cause) => new {cls}(code, message, details, cause),\n")
            init_props, members = [], set()
            for dname, spec in v["details"].items():
                ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                ts = [x for x in ts if x != "null"]
                ty = DETAIL_KINDS[ts[0]] if len(ts) == 1 else "JsonElement"
                if spec.get("x-ish-type"):
                    ty = self.qn(spec["x-ish-type"]) if spec["x-ish-type"] in self.T else DETAIL_X.get(spec["x-ish-type"], "JsonElement")
                    if spec.get("x-ish-list") and spec["x-ish-type"] in self.T:
                        ty = f"IReadOnlyList<{ty}>"
                name = pascal(dname)
                if name in members:
                    raise SystemExit(f"{c} details has two members named {name}")
                members.add(name)
                init_props.append(f'    /// <summary>The details.{dname} member.</summary>\n    [JsonPropertyName({lit(dname)})]\n    public {ty}? {name} {{ get; set; }}\n\n')
            if v["details"]:
                details_records.append(f"/// <summary>The details members of an {c} error.</summary>\npublic sealed record {c}Details\n{{\n" + "".join(init_props).rstrip("\n") + "\n}\n\n")
                ctor = (f"    /// <summary>An {c} error (code {first}) with typed details.</summary>\n"
                        + f"    public {cls}(string message, {c}Details details)\n        : base(message, {lit(first)}, new Dictionary<string, JsonElement>(), null)\n    {{\n        _given = details;\n    }}\n\n    private readonly {c}Details? _given; // the record of an error the caller made\n    private protected override object? Given => (object?)_given ?? base.Given;\n\n")
                accessor = (f"    /// <summary>The details, typed: the record the caller gave, or as Rust reads it from what it sent (null when a required member is missing or of another kind).</summary>\n    public {c}Details? Details => _given ?? Runtime.ErrorDetails<{c}Details>(Code, RawDetails);\n\n")
            else:
                ctor = (f"    /// <summary>An {c} error (code {first}).</summary>\n    public {cls}(string message)\n        : base(message, {lit(first)}, new Dictionary<string, JsonElement>(), null)\n    {{\n    }}\n\n")
                accessor = ""
            exceptions.append(doc(v["doc"]) + f"public sealed class {cls} : IshException\n{{\n{ctor}"
                              f"    internal {cls}(string code, string message, IReadOnlyDictionary<string, JsonElement> details, Exception? cause)\n        : base(message, code, details, cause)\n    {{\n    }}\n\n"
                              f"    /// <summary>The catalogue type of this error: {c}.</summary>\n    public override string Type => {lit(c)};\n\n"
                              + accessor.rstrip("\n") + "\n}\n\n")
        host = "".join(f"        [{lit(code)}] = {lit(e['host'][code]['message'])},\n" for code in LOADER_CODES)
        text = tpl((HERE / "csharp" / "Errors.cs").read_text(encoding="utf-8"), arms="".join(arms), host=host, classes="".join(details_records) + "".join(exceptions).rstrip("\n") + "\n")
        return BANNER + text

    # ---- handlers ----
    def handlers_cs(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "#nullable enable\n\nusing System.Text.Json;\nusing Ish.Harness.Types;\n\nnamespace Ish.Harness;\n\n"]

        def pty(t):
            return None if t is None else self.cs_wire(t)

        for kind, h in kinds.items():
            n = pascal(kind) + "Handler"
            params = [(camel(p["name"]), pty(p["type"])) for p in h["params"]]
            ret = pty(h["returns"])
            decl = ", ".join([f"{t} {p}" for p, t in params] + ["Cancellation cancel"])
            args = ", ".join([p for p, _ in params] + ["cancel"])
            types = ", ".join([t for _, t in params] + ["Cancellation"])
            if ret is None:
                run_ty, fn_ty, async_ty = f"Func<{types}, Task>", f"Action<{types}>", f"Func<{types}, Task>"
                blocking = f"({args}) =>\n            {{\n                try\n                {{\n                    run({args});\n                    return Task.CompletedTask;\n                }}\n                catch (Exception error)\n                {{\n                    return Task.FromException(error);\n                }}\n            }}"
                finish = '    private static async Task<string> Finish(Task task)\n    {\n        await task.ConfigureAwait(false);\n        return "null";\n    }\n'
                done = 'Task.FromResult("null")'
            else:
                run_ty, fn_ty, async_ty = f"Func<{types}, Task<{ret}>>", f"Func<{types}, {ret}>", f"Func<{types}, Task<{ret}>>"
                blocking = f"({args}) =>\n            {{\n                try\n                {{\n                    return Task.FromResult(run({args}));\n                }}\n                catch (Exception error)\n                {{\n                    return Task.FromException<{ret}>(error);\n                }}\n            }}"
                finish = f"    private static async Task<string> Finish(Task<{ret}> task) => Codec.Encode(await task.ConfigureAwait(false));\n"
                done = "Task.FromResult(Codec.Encode(task.Result))"
            task_ty = "Task" if ret is None else f"Task<{ret}>"
            answering = "" if ret != "JsonElement" else (
                f"    /// <summary>A handler from a function whose type allows any value: a task it answers with is asynchronous work.</summary>\n    internal static {n} Answering(Func<{types}, object?> run) =>\n"
                + "        new(" + blocking.replace("Task.FromResult(run(" + args + "))", f"Codec.Answer(run({args}), cancel)") + ", false);\n\n")
            work = (f"    internal Task<string> Work({decl})\n    {{\n        {task_ty} task;\n        try\n        {{\n            task = _run({args});\n"
                    f"            return task.IsCompletedSuccessfully ? {done} : Finish(task);\n        }}\n        catch (Exception error)\n        {{\n            return Task.FromException<string>(error);\n        }}\n    }}\n")
            # how a request's arguments become the handler's parameters
            if kind == "tool":
                route = "(name, args, cancel, id) => new Pending(handler._isAsync, () => handler.Work(name, args, cancel))"
            elif kind == "model":
                route = "(name, args, cancel, id) => new Pending(handler._isAsync, () => handler.Work(Codec.Decode<HostModelRequest>(args), new ModelChunks(id), cancel))"
            elif kind == "storage_close":
                route = "(name, args, cancel, id) => new Pending(handler._isAsync, () => handler.Work(cancel))"
            elif h["params"] and h["params"][0]["type"]["k"] == "json":
                route = "(name, args, cancel, id) => new Pending(handler._isAsync, () => handler.Work(args, cancel))"
            else:
                route = f"(name, args, cancel, id) => new Pending(handler._isAsync, () => handler.Work(Codec.Decode<{self.cs_wire(h['params'][0]['type'])}>(args), cancel))"
            out.append(doc(h["doc"]) + f"internal sealed class {n}\n{{\n    private readonly {run_ty} _run;\n    internal readonly bool _isAsync;\n\n    private {n}({run_ty} run, bool isAsync)\n    {{\n        _run = run;\n        _isAsync = isAsync;\n    }}\n\n"
                       f"    /// <summary>A handler that runs to completion on the calling worker.</summary>\n    internal static {n} Blocking({fn_ty} run) =>\n        new({blocking}, false);\n\n"
                       f"{answering}"
                       f"    /// <summary>An asynchronous handler (usable with the async forms of the calls).</summary>\n    internal static {n} Asynchronous({async_ty} run) => new(run, true);\n\n"
                       f"{work}\n{finish}\n"
                       f"    internal Route AsRoute()\n    {{\n        var handler = this;\n        return {route};\n    }}\n")
            if kind == "tool":
                out.append(TOOL_TABLES)
            out.append("}\n\n")
        return "".join(out)

    # ---- packaging ----
    def csproj(self) -> str:
        return tpl((HERE / "csharp" / "Ish.Harness.csproj").read_text(encoding="utf-8"), version=self.d["package_version"])

    def core_cs(self) -> str:
        return BANNER + tpl((HERE / "csharp" / "Core.cs").read_text(encoding="utf-8"), placeholder=lit(self.d["runtime"]["debug_text"]["placeholder"]))

    def operations_cs(self) -> str:
        """The internal typed operation layer: one method per operation, request in, response out. Not API, and nothing calls it:
        check_sdk_ops_generated.py reads the operation names it spells."""
        parts = []
        for m in self.d["operation_methods"]:
            rq, rs = (self.qn(m["request"]) if m["request"] else None), self.resp_ty(m["response"])
            cancel = m.get("cancellable")
            params = (f"{rq} request" if rq else "") + (", Cancellation? cancel = null" if cancel and rq else "Cancellation? cancel = null" if cancel else "")
            args = ("request" if rq else "null") + (", cancel" if cancel else "")
            parts.append(f"    internal static {rs} {pascal(m['name'])}({params}) =>\n        Core.Call<{rs}>({lit(m['op'])}, {args});\n\n")
        return (BANNER + "#nullable enable\n\nusing System.Text.Json;\n\nnamespace Ish.Harness;\n\n"
                "/// <summary>The typed operation layer: one method per operation, request in, response out. Not API, and nothing calls it:\n"
                "/// check_sdk_ops_generated.py reads the operation names it spells.</summary>\ninternal static class Operations\n{\n" + "".join(parts).rstrip("\n") + "\n}\n")

    def dispatch_cs(self) -> str:
        """Conformance support: the typed operation, called from an operation name and a JSON payload."""
        arms = []
        for m in self.d["operation_methods"]:
            rq, rs = (self.qn(m["request"]) if m["request"] else "JsonElement"), self.resp_ty(m["response"])
            arms.append(f"            {lit(m['op'])} => Send.Typed<{rq}, {rs}>({lit(m['op'])}, payload, cancel, refused),\n")
        return BANNER + tpl((HERE / "csharp" / "Dispatch.cs").read_text(encoding="utf-8"), arms="".join(arms))


def _render_files(description: dict, header_text: str) -> dict[str, str]:
    e = Emitter(description)
    runtime = tpl((HERE / "csharp" / "Runtime.cs").read_text(encoding="utf-8"), blocking_mask=str(description["runtime"]["session"]["blocking_call_mask"]),
                  handle_release=description["runtime"]["finalizers"]["operation"])
    classes, agent = e.classes_cs(), e.agent_cs()
    e.check_holds([classes, agent])
    files = {
        "Ish.Harness.csproj": e.csproj(),
        "native/Native.g.cs": native_cs(description, header_text),
        "ish/Runtime.g.cs": BANNER + runtime,
        "ish/Errors.g.cs": e.errors_cs(),
        "ish/Handlers.g.cs": e.handlers_cs(),
        "ish/Core.g.cs": e.core_cs(),
        "ish/Operations.g.cs": e.operations_cs(),
        "ish/Compose.g.cs": BANNER + (HERE / "csharp" / "Compose.cs").read_text(encoding="utf-8"),
        "ish/Classes.g.cs": classes,
        "ish/Agent.g.cs": agent,
        "conformance/Dispatch.g.cs": e.dispatch_cs(),
    }
    files.update(e.types_cs())
    return files


def render_files(description: dict, header_text: str) -> dict[str, str]:
    return _render_files(description, header_text)
