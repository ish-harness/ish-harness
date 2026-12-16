"""C# emitter: the whole C# SDK (sdks/csharp) from the one SDK description (sdks/generator/describe/api.json).

Nothing in the SDK is hand-written: the native-library loader and the raw FFI binding are generated from sdks/c/include/ish.h and
the description's `library` rules; the runtime text in emit/csharp/Runtime.cs is the C# form of the description's runtime section (JSON
codec, completion session, cancellation bridge); types, errors, handlers, the client, the facades and the agent entry points follow the
description exactly as the Rust reference emitter (emit/rust.py) does. Python stdlib only.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

from csharp_classes import ClassesMixin
from csharp_native import native_cs
from csharp_util import BANNER, EXCEPTION_MEMBERS, camel, const_name, doc, lit, member, pascal, tpl
from client_name import client_type, resolve

HERE = Path(__file__).resolve().parent

SIMPLE = {"string": "string", "integer": "long", "number": "double", "boolean": "bool", "json": "JsonElement"}
DETAIL_KINDS = {"string": "string", "integer": "long", "number": "double", "boolean": "bool",
                "object": "IReadOnlyDictionary<string, JsonElement>", "array": "IReadOnlyList<JsonElement>"}
TOOL_TABLES = """
    /// <summary>A route serving every callback name from a table of handlers (a name not in the table is not registered).</summary>
    internal static Route Table(IReadOnlyDictionary<string, ToolHandler> map)
    {
        var table = new Dictionary<string, ToolHandler>(map);
        return (name, args, cancel, id) => table.TryGetValue(name, out var handler)
            ? new Pending(handler._isAsync, () => handler.Work(name, args, cancel))
            : Runtime.Require<Pending>("handler", "not_registered", name);
    }

    /// <summary>A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments.</summary>
    internal static Route Selected(IReadOnlyDictionary<string, ToolHandler> map, string field, string subject)
    {
        var table = new Dictionary<string, ToolHandler>(map);
        return (name, args, cancel, id) =>
        {
            var key = Codec.Member<string>(Codec.Lenient<Dictionary<string, JsonElement>>(args), field);
            return key is not null && table.TryGetValue(key, out var handler)
                ? new Pending(handler._isAsync, () => handler.Work(key, args, cancel))
                : Runtime.Require<Pending>(subject, "not_registered", key);
        };
    }
"""
USINGS = "#nullable enable\n\nusing System.Text.Json;\nusing System.Text.Json.Serialization;\n\nnamespace Ish.Harness;\n\n"


class Emitter(ClassesMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]
        self.ops = d["operations"]
        self.unions: dict[str, str] = {}
        for n, t in self.T.items():
            if t["kind"] == "union":
                for v in t["variants"]:
                    if v in self.unions:
                        raise SystemExit(f"{v} is a variant of two unions")
                    self.unions[v] = n
        public = set(self.T) | set(d["facades"])
        for reserved in ("Session", "Route", "Library", "Runtime", "Codec", "Errors", "NativeToken", "HandleCell", "Prepared", "Pending", "TaskLink", "FloatConverter", "UnionConverter", "Cancellation",
                         "OpenEnumConverter", client_type(d), "IshException", "ClientOptions", "AgentHandlers", "HostTool", "HostWorkflow", "HostSubagent",
                         "AgentStream", "ModelChunks", "AsyncDelegationFleet", "AgentHttpServer", "Dispatch"):
            if reserved in public:
                raise SystemExit(f"description type {reserved} collides with an SDK runtime type")

    # ---- type references ----
    def cs(self, t: dict) -> str:
        k = t["k"]
        if k in SIMPLE:
            return SIMPLE[k]
        if k == "list":
            return f"IReadOnlyList<{self.cs(t['of'])}>"
        if k == "map":
            return f"IReadOnlyDictionary<string, {self.cs(t['of'])}>"
        if k == "chunk_sink":
            return "ModelChunks"
        return t["name"]

    def resp_ty(self, name: str | None) -> str:
        return name if name else "JsonElement"

    def field_ty(self, struct: dict, f: dict) -> tuple[str, bool]:
        """(C# type, optional) of a struct member: every member of a request-reachable struct is optional."""
        base = self.cs(f["type"])
        return base + "?", True

    # ---- types ----
    def types_cs(self) -> str:
        out = [BANNER, USINGS]
        for name in sorted(self.T):
            t = self.T[name]
            out.append({"enum": self.enum_cs, "struct": self.struct_cs, "union": self.union_cs}[t["kind"]](t))
        return "".join(out)

    def enum_cs(self, t: dict) -> str:
        n = t["name"]
        seen: set[str] = set()
        consts = "".join(f"    public static readonly {n} {const_name(v['name'], n, seen)} = new({lit(v['value'])});\n\n" for v in t["values"])
        return (doc(t["doc"]) + f"[JsonConverter(typeof(OpenEnumConverter<{n}>))]\npublic readonly struct {n} : IEquatable<{n}>\n{{\n"
                f"    /// <summary>An open enum value: any string is carried to Rust, which validates it.</summary>\n    public {n}(string value)\n    {{\n        Value = value;\n    }}\n\n"
                f"    /// <summary>The value as text.</summary>\n    public string Value {{ get; }}\n\n{consts}"
                f"    public bool Equals({n} other) => string.Equals(Value, other.Value, StringComparison.Ordinal);\n\n"
                f"    public override bool Equals(object? obj) => obj is {n} other && Equals(other);\n\n"
                f"    public override int GetHashCode() => HashCode.Combine(Value);\n\n"
                f"    public override string ToString() => string.Concat(Value);\n\n"
                f"    public static bool operator ==({n} left, {n} right) => left.Equals(right);\n\n"
                f"    public static bool operator !=({n} left, {n} right) => !left.Equals(right);\n\n"
                f"    public static implicit operator {n}(string value) => new(value);\n}}\n\n")

    def struct_cs(self, t: dict) -> str:
        n = t["name"]
        union = self.unions.get(n)
        lines = [doc(t["doc"])]
        if t.get("union_member"):
            lines.append("[JsonUnmappedMemberHandling(JsonUnmappedMemberHandling.Disallow)]\n")
        lines.append(f"public sealed record {n}{' : ' + union if union else ''}\n{{\n")
        names: set[str] = set()
        for f in t["fields"]:
            ty, optional = self.field_ty(t, f)
            name = member(f["name"], n)
            if name in names:
                raise SystemExit(f"{n} has two members named {name}")
            names.add(name)
            lines.append(doc(f["doc"], "    ") + f"    [JsonPropertyName({lit(f['key'])})]\n")
            ft = f["type"]
            if ft["k"] == "type" and self.T[ft["name"]].get("string_shorthand"):
                lines.append(f"    [JsonConverter(typeof({ft['name']}Shorthand))]\n")
            elif ft["k"] in ("list", "map") and ft["of"]["k"] == "type" and self.T[ft["of"]["name"]].get("string_shorthand"):
                raise SystemExit(f"{n}.{f['key']}: a string shorthand inside a list or map is not supported")
            lines.append(f"    public {ty} {name} {{ get; set; }}\n\n")
        if t["open"] and not t.get("union_member"):
            if "Extra" in names:
                raise SystemExit(f"{n} has a member named Extra")
            lines.append("    /// <summary>Members this SDK version does not know, kept as given.</summary>\n    [JsonExtensionData]\n    public Dictionary<string, JsonElement> Extra { get; set; } = new();\n\n")
        if t.get("string_shorthand"):
            f = next(x for x in t["fields"] if x["key"] == t["string_shorthand"])
            lines.append(f"    /// <summary>The value naming only its `{f['key']}` (the schema's string shorthand): Rust resolves the rest.</summary>\n"
                         f"    public static {n} From{pascal(f['name'])}(string value) => new() {{ {member(f['name'], n)} = value }};\n\n")
        text = "".join(lines).rstrip("\n") + "\n}\n\n"
        if t.get("string_shorthand"):
            f = next(x for x in t["fields"] if x["key"] == t["string_shorthand"])
            text += (f"/// <summary>Reads a string as the value naming only its `{f['key']}`, any other JSON as the value itself.</summary>\n"
                     f"internal sealed class {n}Shorthand : JsonConverter<{n}>\n{{\n"
                     f"    public override {n}? Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) =>\n"
                     f"        reader.TokenType == JsonTokenType.String ? {n}.From{pascal(f['name'])}(reader.GetString()!) : JsonSerializer.Deserialize<{n}>(ref reader, options);\n\n"
                     f"    public override void Write(Utf8JsonWriter writer, {n} value, JsonSerializerOptions options) => JsonSerializer.Serialize(writer, value, options);\n}}\n\n")
        return text

    def union_cs(self, t: dict) -> str:
        n = t["name"]
        arms = "".join(f"        [{lit(v)}] = (root, options) => root.Deserialize<{v}>(options),\n" for v in t["variants"])
        converter = (f"internal sealed class {n}Converter : UnionConverter<{n}>\n{{\n"
                     f"    private static readonly IReadOnlyDictionary<string, Func<JsonElement, JsonSerializerOptions, {n}?>> Table = new Dictionary<string, Func<JsonElement, JsonSerializerOptions, {n}?>>\n    {{\n"
                     f"{arms}"
                     f"    }};\n\n"
                     f"    protected override string Union => {lit(n)};\n\n"
                     f"    protected override IReadOnlyDictionary<string, Func<JsonElement, JsonSerializerOptions, {n}?>> Variants => Table;\n}}\n\n")
        return doc(t["doc"]) + f"[JsonConverter(typeof({n}Converter))]\npublic abstract record {n};\n\n" + converter

    # ---- errors ----
    def errors_cs(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        details_records, exceptions, arms = [], [], []
        for c, v in classes.items():
            first = v["codes"][0]
            for code in v["codes"]:
                arms.append(f"        [{lit(code)}] = (code, message, details, cause) => new {c}Exception(code, message, details, cause),\n")
            init_props, members = [], set()
            for dname, spec in v["details"].items():
                ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                ts = [x for x in ts if x != "null"]
                single = len(ts) == 1
                ty = DETAIL_KINDS[ts[0]] if single else "JsonElement"
                if spec.get("x-ish-type"):
                    ty = spec["x-ish-type"]
                name = pascal(dname)
                if name in members:
                    raise SystemExit(f"{c} details has two members named {name}")
                members.add(name)
                init_props.append(f'    /// <summary>The details.{dname} member.</summary>\n    [JsonPropertyName({lit(dname)})]\n    public {ty}? {name} {{ get; set; }}\n\n')
            if v["details"]:
                details_records.append(f"/// <summary>The details members of an {c} error.</summary>\npublic sealed record {c}Details\n{{\n" + "".join(init_props).rstrip("\n") + "\n}\n\n")
                ctor = (f"    /// <summary>An {c} error (code {first}) with typed details.</summary>\n"
                        + f"    public {c}Exception(string message, {c}Details? details = null)\n        : base(message, {lit(first)}, Codec.ToObject(details))\n    {{\n    }}\n\n")
                accessor = f"    /// <summary>The typed details, read by Rust (`ish_ffi_error_details`); null when the error has none.</summary>\n    public {c}Details? TypedDetails() => ErrorDetailsAs<{c}Details>();\n\n"
            else:
                ctor = (f"    /// <summary>An {c} error (code {first}).</summary>\n    public {c}Exception(string message)\n        : base(message, {lit(first)})\n    {{\n    }}\n\n")
                accessor = ""
            exceptions.append(doc(v["doc"]) + f"public sealed class {c}Exception : IshException\n{{\n{ctor}"
                              f"    internal {c}Exception(string code, string message, IReadOnlyDictionary<string, JsonElement>? details, Exception? cause)\n        : base(message, code, details, cause)\n    {{\n    }}\n\n"
                              f"    /// <summary>The catalogue type of this error: {c}.</summary>\n    public override string Type => {lit(c)};\n\n"
                              + accessor.rstrip("\n") + "\n}\n\n")
        host = "".join(f"        [{lit(code)}] = {lit(v['message'])},\n" for code, v in e["host"].items())
        return BANNER + tpl((HERE / "csharp" / "Errors.cs").read_text(encoding="utf-8"), arms="".join(arms), host=host, classes="".join(details_records) + "".join(exceptions).rstrip("\n") + "\n")

    # ---- handlers ----
    def handlers_cs(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "#nullable enable\n\nusing System.Text.Json;\n\nnamespace Ish.Harness;\n\n"]

        def pty(t):
            return None if t is None else self.cs(t)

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
                route = f"(name, args, cancel, id) => new Pending(handler._isAsync, () => handler.Work(Codec.Decode<{self.cs(h['params'][0]['type'])}>(args), cancel))"
            out.append(doc(h["doc"]) + f"public sealed class {n}\n{{\n    private readonly {run_ty} _run;\n    internal readonly bool _isAsync;\n\n    private {n}({run_ty} run, bool isAsync)\n    {{\n        _run = run;\n        _isAsync = isAsync;\n    }}\n\n"
                       f"    /// <summary>A handler that runs to completion on the calling worker.</summary>\n    public static {n} Blocking({fn_ty} run) =>\n        new({blocking}, false);\n\n"
                       f"    /// <summary>An asynchronous handler (usable with the async forms of the calls).</summary>\n    public static {n} Asynchronous({async_ty} run) => new(run, true);\n\n"
                       f"{work}\n{finish}\n"
                       f"    internal Route AsRoute()\n    {{\n        var handler = this;\n        return {route};\n    }}\n")
            if kind == "tool":
                out.append(TOOL_TABLES)
            out.append("}\n\n")
        out.append(self.agent_handlers_cs())
        return "".join(out)

    def agent_handlers_cs(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        out = [doc(ah["description"])]
        out.append("/// <summary>A host tool: its descriptor and the handler that runs it.</summary>\npublic sealed record HostTool\n{\n    /// <summary>The tool's descriptor.</summary>\n    public ToolDescriptor? Descriptor { get; set; }\n\n    /// <summary>The handler that runs the tool.</summary>\n    public ToolHandler? Handler { get; set; }\n}\n\n")
        out.append("/// <summary>A host workflow: its descriptor and the handler that runs it.</summary>\npublic sealed record HostWorkflow\n{\n    /// <summary>The workflow's descriptor.</summary>\n    public ToolDescriptor? Descriptor { get; set; }\n\n    /// <summary>The handler that runs the subagent.</summary>\n    public ToolHandler? Handler { get; set; }\n}\n\n")
        out.append("/// <summary>A host subagent: its descriptor and the handler that runs it.</summary>\npublic sealed record HostSubagent\n{\n    /// <summary>The subagent's descriptor.</summary>\n    public HostSubagentDescriptor? Descriptor { get; set; }\n\n    /// <summary>The handler that runs the subagent.</summary>\n    public ToolHandler? Handler { get; set; }\n}\n\n")
        fields = []
        for f in ah["fields"]:
            kn = pascal(f["kind"]) + "Handler"
            if f.get("list"):
                ty, init = f"IReadOnlyList<{f['list']}>", " = [];"
            elif f.get("map"):
                ty, init = f"IReadOnlyDictionary<string, {kn}>", f" = new Dictionary<string, {kn}>();"
            else:
                ty, init = f"{kn}?", ""
            fields.append(doc(f["doc"], "    ") + f"    public {ty} {pascal(f['name'])} {{ get; set; }}{init}\n\n")
        out.append("public sealed record AgentHandlers\n{\n" + "".join(fields).rstrip("\n") + "\n}\n\n")
        return "".join(out)

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "", cancellable: bool = False) -> str:
        rq, rs = req or "JsonElement", self.resp_ty(resp)
        n = pascal(name)
        if cancellable:
            return (doc(docs, "    ") + f"    public {rs} {n}({rq} request, Cancellation? cancellation = null) =>\n        Call<{rs}>({lit(op)}, request, cancellation);\n\n"
                    + f"    /// <summary>The async form of `{n}`; cancelling `cancellationToken` cancels the Rust operation as `cancellation.Cancel()` does.</summary>\n    public Task<{rs}> {n}Async({rq} request, Cancellation? cancellation = null, CancellationToken cancellationToken = default) =>\n        CallAsync<{rs}>({lit(op)}, request, cancellation, cancellationToken);\n\n")
        return (doc(docs, "    ") + f"    public {rs} {n}({rq} request) =>\n        Call<{rs}>({lit(op)}, request);\n\n"
                + f"    /// <summary>The async form of `{n}`.</summary>\n    public Task<{rs}> {n}Async({rq} request) =>\n        CallAsync<{rs}>({lit(op)}, request);\n\n")

    def client_cs(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"], bool(m.get("cancellable"))) for m in self.d["client_methods"])
        return BANNER + tpl((HERE / "csharp" / "Client.cs").read_text(encoding="utf-8"), methods=methods.rstrip("\n") + "\n")

    # ---- packaging ----
    def csproj(self) -> str:
        return tpl((HERE / "csharp" / "Ish.Harness.csproj").read_text(encoding="utf-8"), version=self.d["package_version"])

    def dispatch_cs(self) -> str:
        """Conformance support: the typed client method of an operation, called from an operation name and a JSON payload."""
        arms = []
        for m in self.d["client_methods"]:
            rq, rs = m["request"] or "JsonElement", self.resp_ty(m["response"])
            cancel = ", cancel" if m.get("cancellable") else ""
            arms.append(f"            {lit(m['op'])} => Wrap(client.{pascal(m['name'])}(Typed<{rq}>(payload){cancel})),\n")
        return BANNER + tpl((HERE / "csharp" / "Dispatch.cs").read_text(encoding="utf-8"), arms="".join(arms))


def _render_files(description: dict, header_text: str) -> dict[str, str]:
    e = Emitter(description)
    runtime = tpl((HERE / "csharp" / "Runtime.cs").read_text(encoding="utf-8"), blocking_mask=str(description["runtime"]["session"]["blocking_call_mask"]))
    return {
        "Ish.Harness.csproj": e.csproj(),
        "native/Native.g.cs": native_cs(description, header_text),
        "ish/Runtime.g.cs": BANNER + runtime,
        "ish/Errors.g.cs": e.errors_cs(),
        "ish/Types.g.cs": e.types_cs(),
        "ish/Handlers.g.cs": e.handlers_cs(),
        "ish/%%CLIENT%%.g.cs": e.client_cs(),
        "ish/Facades.g.cs": e.facades_cs(),
        "ish/Agent.g.cs": e.agent_cs(),
        "conformance/Dispatch.g.cs": e.dispatch_cs(),
    }


def render_files(description: dict, header_text: str) -> dict[str, str]:
    result = _render_files(description, header_text)
    return resolve(description, result)
