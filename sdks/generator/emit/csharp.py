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

HERE = Path(__file__).resolve().parent

SIMPLE = {"string": "string", "integer": "long", "number": "double", "boolean": "bool", "json": "JsonElement"}
DETAIL_KINDS = {"string": "string", "integer": "long", "number": "double", "boolean": "bool",
                "object": "IReadOnlyDictionary<string, JsonElement>", "array": "IReadOnlyList<JsonElement>"}
DETAIL_READERS = {"string": "DetailString", "integer": "DetailLong", "number": "DetailDouble", "boolean": "DetailBool",
                  "object": "DetailObject", "array": "DetailArray"}
TOOL_TABLES = """
    /// <summary>A route serving every callback name from a table of handlers (a name not in the table is not registered).</summary>
    internal static Route Table(IReadOnlyDictionary<string, ToolHandler> map)
    {
        var table = new Dictionary<string, ToolHandler>(map);
        return (name, args, cancel, id) => table.TryGetValue(name, out var handler)
            ? handler.Work(name, args, cancel)
            : Runtime.Require<Task<string>>("handler", "not_registered", name);
    }

    /// <summary>A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments.</summary>
    internal static Route Selected(IReadOnlyDictionary<string, ToolHandler> map, string field, string subject)
    {
        var table = new Dictionary<string, ToolHandler>(map);
        return (name, args, cancel, id) =>
        {
            var key = Codec.Text(args, field);
            return table.TryGetValue(key, out var handler)
                ? handler.Work(key, args, cancel)
                : Runtime.Require<Task<string>>(subject, "not_registered", key);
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
        for reserved in ("Session", "Route", "Library", "Runtime", "Codec", "Errors", "NativeToken", "HandleCell", "Prepared", "FloatConverter", "IshUnion",
                         "OpenEnumConverter", "UnionConverter", "IshClient", "IshException", "ClientOptions", "AgentHandlers", "HostTool", "HostWorkflow", "HostSubagent",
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
        optional = bool(struct.get("all_optional")) or not f["required"] or f["nullable"]
        base = self.cs(f["type"])
        return (base + "?" if optional else base), optional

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
                f"    public bool Equals({n} other) => string.Equals(Value ?? \"\", other.Value ?? \"\", StringComparison.Ordinal);\n\n"
                f"    public override bool Equals(object? obj) => obj is {n} other && Equals(other);\n\n"
                f"    public override int GetHashCode() => (Value ?? \"\").GetHashCode();\n\n"
                f"    public override string ToString() => Value ?? \"\";\n\n"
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
            if t["direction"] == "response" and f["required"] and f["nullable"]:
                lines.append("    [JsonIgnore(Condition = JsonIgnoreCondition.Never)]\n")
            ft = f["type"]
            if ft["k"] == "json" and optional:
                lines.append("    [JsonConverter(typeof(PresentJsonConverter))]\n")
            if ft["k"] == "type" and self.T[ft["name"]].get("string_shorthand"):
                lines.append(f"    [JsonConverter(typeof({ft['name']}Shorthand))]\n")
            elif ft["k"] in ("list", "map") and ft["of"]["k"] == "type" and self.T[ft["of"]["name"]].get("string_shorthand"):
                raise SystemExit(f"{n}.{f['key']}: a string shorthand inside a list or map is not supported")
            if optional:
                lines.append(f"    public {ty} {name} {{ get; init; }}\n\n")
            elif f["type"]["k"] == "list":
                lines.append(f"    public {ty} {name} {{ get; init; }} = [];\n\n")
            elif f["type"]["k"] == "map":
                lines.append(f"    public {ty} {name} {{ get; init; }} = new Dictionary<string, {self.cs(f['type']['of'])}>();\n\n")
            else:
                lines.append(f"    public required {ty} {name} {{ get; init; }}\n\n")
        if t["open"] and not t.get("union_member"):
            if "Extra" in names:
                raise SystemExit(f"{n} has a member named Extra")
            lines.append("    /// <summary>Members this SDK version does not know, kept as given.</summary>\n    [JsonExtensionData]\n    public Dictionary<string, JsonElement>? Extra { get; init; }\n\n")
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
        variants = ", ".join(f"typeof({v})" for v in t["variants"])
        return doc(t["doc"]) + f"[JsonConverter(typeof(UnionConverter<{n}>))]\n[IshUnion({variants})]\npublic abstract record {n};\n\n"

    # ---- errors ----
    def errors_cs(self) -> str:
        e = self.d["errors"]
        classes = e["classes"]
        details_records, exceptions, arms = [], [], []
        for c, v in classes.items():
            first = v["codes"][0]
            for code in v["codes"]:
                arms.append(f"            {lit(code)} => new {c}Exception({lit(code)}, message, details, cause),\n")
            props, init_props, members = [], [], set()
            for dname, spec in v["details"].items():
                ts = spec["type"] if isinstance(spec["type"], list) else [spec["type"]]
                ts = [x for x in ts if x != "null"]
                single = len(ts) == 1
                ty = DETAIL_KINDS[ts[0]] if single else "JsonElement"
                reader = DETAIL_READERS[ts[0]] if single else "DetailJson"
                name = pascal(dname)
                if name in EXCEPTION_MEMBERS or name == f"{c}Exception" or name in members:
                    name = "Detail" + name
                members.add(name)
                props.append(f"    /// <summary>The error's details.{dname} member (absent or of another type: null).</summary>\n    public {ty}? {name} => {reader}({lit(dname)});\n\n")
                init_props.append(f'    /// <summary>The details.{dname} member.</summary>\n    [JsonPropertyName({lit(dname)})]\n    public {ty}? {name} {{ get; init; }}\n\n')
            if v["details"]:
                details_records.append(f"/// <summary>The details members of an {c} error.</summary>\npublic sealed record {c}Details\n{{\n" + "".join(init_props).rstrip("\n") + "\n}\n\n")
                ctor = (f"    /// <summary>An {c} error (code {first}) with typed details; details that are not an object are carried as {{\"value\": ...}}.</summary>\n"
                        f"    public {c}Exception(string message, {c}Details? details = null, Exception? cause = null)\n        : base({lit(first)}, message, details is null ? null : Codec.ToElement(details), cause)\n    {{\n    }}\n\n")
            else:
                ctor = (f"    /// <summary>An {c} error (code {first}).</summary>\n    public {c}Exception(string message, Exception? cause = null)\n        : base({lit(first)}, message, null, cause)\n    {{\n    }}\n\n")
            exceptions.append(doc(v["doc"]) + f"public sealed class {c}Exception : IshException\n{{\n{ctor}"
                              f"    internal {c}Exception(string code, string message, JsonElement details, Exception? cause)\n        : base(code, message, details, cause)\n    {{\n    }}\n\n"
                              + "".join(props).rstrip("\n") + "\n}\n\n")
        return BANNER + tpl((HERE / "csharp" / "Errors.cs").read_text(encoding="utf-8"), arms="".join(arms), classes="".join(details_records) + "".join(exceptions).rstrip("\n") + "\n")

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
            decl = ", ".join([f"{t} {p}" for p, t in params] + ["CancellationToken cancel"])
            args = ", ".join([p for p, _ in params] + ["cancel"])
            types = ", ".join([t for _, t in params] + ["CancellationToken"])
            if ret is None:
                run_ty, fn_ty, async_ty = f"Func<{types}, Task>", f"Action<{types}>", f"Func<{types}, Task>"
                blocking = f"({args}) =>\n            {{\n                try\n                {{\n                    f({args});\n                    return Task.CompletedTask;\n                }}\n                catch (Exception error)\n                {{\n                    return Task.FromException(error);\n                }}\n            }}"
                finish = '    private static async Task<string> Finish(Task task)\n    {\n        await task.ConfigureAwait(false);\n        return "null";\n    }\n'
                done = 'Task.FromResult("null")'
            else:
                run_ty, fn_ty, async_ty = f"Func<{types}, Task<{ret}>>", f"Func<{types}, {ret}>", f"Func<{types}, Task<{ret}>>"
                blocking = f"({args}) =>\n            {{\n                try\n                {{\n                    return Task.FromResult(f({args}));\n                }}\n                catch (Exception error)\n                {{\n                    return Task.FromException<{ret}>(error);\n                }}\n            }}"
                finish = f"    private static async Task<string> Finish(Task<{ret}> task) => Codec.Encode(await task.ConfigureAwait(false));\n"
                done = "Task.FromResult(Codec.Encode(task.Result))"
            task_ty = "Task" if ret is None else f"Task<{ret}>"
            work = (f"    internal Task<string> Work({decl})\n    {{\n        {task_ty} task;\n        try\n        {{\n            task = _run({args});\n"
                    f"            return task.IsCompletedSuccessfully ? {done} : Finish(task);\n        }}\n        catch (Exception error)\n        {{\n            return Task.FromException<string>(error);\n        }}\n    }}\n")
            # how a request's arguments become the handler's parameters
            if kind == "tool":
                route = "(name, args, cancel, id) => handler.Work(name, args, cancel)"
            elif kind == "model":
                route = "(name, args, cancel, id) => handler.Work(Codec.Decode<HostModelRequest>(args), new ModelChunks(id), cancel)"
            elif kind == "storage_close":
                route = "(name, args, cancel, id) => handler.Work(cancel)"
            elif h["params"] and h["params"][0]["type"]["k"] == "json":
                route = "(name, args, cancel, id) => handler.Work(args, cancel)"
            else:
                route = f"(name, args, cancel, id) => handler.Work(Codec.Decode<{self.cs(h['params'][0]['type'])}>(args), cancel)"
            out.append(doc(h["doc"]) + f"public sealed class {n}\n{{\n    private readonly {run_ty} _run;\n\n    private {n}({run_ty} run)\n    {{\n        _run = run;\n    }}\n\n"
                       f"    /// <summary>A handler that runs to completion on the calling worker.</summary>\n    public static {n} Blocking({fn_ty} f) =>\n        new({blocking});\n\n"
                       f"    /// <summary>An asynchronous handler (usable with the async forms of the calls).</summary>\n    public static {n} Asynchronous({async_ty} f) => new(f);\n\n"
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
        out.append("/// <summary>A host tool: its descriptor and the handler that runs it.</summary>\npublic sealed record HostTool\n{\n    /// <summary>The tool's descriptor.</summary>\n    public required ToolDescriptor Descriptor { get; init; }\n\n    /// <summary>The handler that runs the tool.</summary>\n    public required ToolHandler Handler { get; init; }\n}\n\n")
        out.append("/// <summary>A host workflow: its descriptor and the handler that runs it.</summary>\npublic sealed record HostWorkflow\n{\n    /// <summary>The workflow's descriptor.</summary>\n    public required ToolDescriptor Descriptor { get; init; }\n\n    /// <summary>The handler that runs the subagent.</summary>\n    public required ToolHandler Handler { get; init; }\n}\n\n")
        out.append("/// <summary>A host subagent: its descriptor and the handler that runs it.</summary>\npublic sealed record HostSubagent\n{\n    /// <summary>The subagent's descriptor.</summary>\n    public required HostSubagentDescriptor Descriptor { get; init; }\n\n    /// <summary>The handler that runs the subagent.</summary>\n    public required ToolHandler Handler { get; init; }\n}\n\n")
        fields = []
        for f in ah["fields"]:
            kn = pascal(f["kind"]) + "Handler"
            if f.get("list"):
                ty, init = f"IReadOnlyList<{f['list']}>", " = [];"
            elif f.get("map"):
                ty, init = f"IReadOnlyDictionary<string, {kn}>", f" = new Dictionary<string, {kn}>();"
            else:
                ty, init = f"{kn}?", ""
            fields.append(doc(f["doc"], "    ") + f"    public {ty} {pascal(f['name'])} {{ get; init; }}{init}\n\n")
        out.append("public sealed record AgentHandlers\n{\n" + "".join(fields).rstrip("\n") + "\n}\n\n")
        return "".join(out)

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str = "") -> str:
        rq, rs = req or "JsonElement", self.resp_ty(resp)
        optional = self.optional_request(req)
        param = f"{rq}? request = null" if optional else f"{rq} request"
        arg = "request ?? new " + rq + "()" if optional and req else "request"
        n = pascal(name)
        return (doc(docs, "    ") + f"    public {rs} {n}({param}, CancellationToken cancellationToken = default) =>\n        Call<{rs}>({lit(op)}, {arg}, cancellationToken);\n\n"
                + f"    /// <summary>The async form of `{n}`.</summary>\n    public Task<{rs}> {n}Async({param}, CancellationToken cancellationToken = default) =>\n        CallAsync<{rs}>({lit(op)}, {arg}, cancellationToken);\n\n")

    def optional_request(self, req: str | None) -> bool:
        """A request with no required member may be left out: the SDK sends the empty request."""
        return bool(req) and not any(f["required"] for f in self.T[req]["fields"])

    def client_cs(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"]) for m in self.d["client_methods"])
        return BANNER + tpl((HERE / "csharp" / "Client.cs").read_text(encoding="utf-8"), methods=methods.rstrip("\n") + "\n")

    # ---- packaging ----
    def csproj(self) -> str:
        return tpl((HERE / "csharp" / "Ish.Harness.csproj").read_text(encoding="utf-8"), version=self.d["package_version"])

    def dispatch_cs(self) -> str:
        """Conformance support: the typed client method of an operation, called from an operation name and a JSON payload."""
        arms = []
        for m in self.d["client_methods"]:
            rq, rs = m["request"] or "JsonElement", self.resp_ty(m["response"])
            arms.append(f"            {lit(m['op'])} => Wrap(client.{pascal(m['name'])}(Typed<{rq}>(payload))),\n")
        return BANNER + tpl((HERE / "csharp" / "Dispatch.cs").read_text(encoding="utf-8"), arms="".join(arms))


def render_files(description: dict, header_text: str) -> dict[str, str]:
    e = Emitter(description)
    runtime = (HERE / "csharp" / "Runtime.cs").read_text(encoding="utf-8")
    return {
        "Ish.Harness.csproj": e.csproj(),
        "native/Native.g.cs": native_cs(description, header_text),
        "ish/Runtime.g.cs": BANNER + runtime,
        "ish/Errors.g.cs": e.errors_cs(),
        "ish/Types.g.cs": e.types_cs(),
        "ish/Handlers.g.cs": e.handlers_cs(),
        "ish/Client.g.cs": e.client_cs(),
        "ish/Facades.g.cs": e.facades_cs(),
        "ish/Agent.g.cs": e.agent_cs(),
        "conformance/Dispatch.g.cs": e.dispatch_cs(),
    }
