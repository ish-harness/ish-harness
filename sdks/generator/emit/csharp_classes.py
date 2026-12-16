"""C# emission of the classes: facades, entry classes, the agent entry points and the stream."""

from __future__ import annotations

from pathlib import Path

from csharp_util import BANNER, camel, doc, lit, member, pascal, tpl

HERE = Path(__file__).resolve().parent

USINGS = ("#nullable enable\n\nusing System.Text.Json;\nusing System.Text.Json.Nodes;\nusing System.Text.Json.Serialization;\n\nnamespace Ish.Harness;\n\n")
RESERVED_FACADE_MEMBERS = {"Create", "CreateAsync", "Attach", "Borrow", "HandleId", "Close", "CloseAsync", "Dispose", "WithEngine"}


class ClassesMixin:
    # ---- shared pieces ----
    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def fld(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def mname(self, struct: str, key: str) -> str:
        """The C# member name of a struct member (the same rule struct_cs uses)."""
        return member(self.fld(struct, key)["name"], struct)

    def literal(self, struct: str, key: str, value) -> str:
        t = self.fld(struct, key)["type"]
        if t["k"] == "boolean":
            return "true" if value else "false"
        if t["k"] == "type":
            return f"new {t['name']}({lit(value)})"
        if t["k"] == "string":
            return lit(value)
        raise SystemExit(f"fixed value for {struct}.{key} of type {t}")

    def opt_ty(self, t: dict) -> str:
        """Type a facade options record keeps a value in: an enum is kept as its text (any string is valid)."""
        if t["k"] == "type" and self.T[t["name"]]["kind"] == "enum":
            return "string"
        return self.cs(t)

    def result_type(self, resp: str | None, result: dict) -> tuple[str | None, str]:
        """(C# return type or None for void, expression turning `response` into it)."""
        if result["kind"] == "ack":
            return None, ""
        if result["kind"] == "whole":
            return self.resp_ty(resp), "response"
        f = self.fld(resp, result["field"])
        ty, _ = self.field_ty(self.T[resp], f)
        return ty, f"response.{member(f['name'], resp)}"

    def fills(self, request_type: str | None, fixed: dict, owner: dict, indent: str = "        ") -> str:
        """The statement that has Rust merge the facade's own members into the request (`agent.request.layer`): the constructor values
        under the request, the handle and the fixed members over it."""
        if request_type is None:
            return ""
        over, under = [], []
        if owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]):
            over.append(f'[{lit(owner["handle_field"])}] = _handle.Id()')
        for key, value in fixed.items():
            over.append(f"[{lit(key)}] = {self.literal(request_type, key, value)}")
        for item in owner.get("constructor_fields", []) + owner.get("request_defaults", []):
            if self.has_key(request_type, item["key"]):
                under.append(f'[{lit(item["key"])}] = _options.{pascal(item["name"])}')
        if not over and not under:
            return ""
        below = f"new Dictionary<string, object?> {{ {', '.join(under)} }}" if under else "null"
        above = f"new Dictionary<string, object?> {{ {', '.join(over)} }}" if over else "null"
        return f"{indent}request = _client.Layer(request, {below}, {above});\n"

    def request_param(self, rq: str | None) -> tuple[str, str]:
        """(parameter text, statement that defaults it): every call takes its one typed request, never optional."""
        return f"{rq or 'JsonElement'} request", ""

    # ---- facades ----
    def facade_cs(self, f: dict) -> str:
        n = f["name"]
        has_opts = bool(f["constructor_fields"] or f["request_defaults"])
        opt_items = f["constructor_fields"] + f["request_defaults"]
        creator = f["creator"]
        out = []
        if has_opts:
            fields = "".join(f"    public {self.opt_ty(i['type'])}? {pascal(i['name'])} {{ get; set; }}\n\n" for i in opt_items)
            out.append(f"/// <summary>Values the constructor of `{n}` carries and a request that leaves them unset gets.</summary>\npublic sealed record {n}Options\n{{\n{fields.rstrip(chr(10))}\n}}\n\n")
        opts_ty = f"{n}Options"
        opts_param = f", {opts_ty} options" if has_opts else ""
        created_ty = creator["response"] if f["properties"] else None
        fields = ["    private readonly %%CLIENT%% _client;\n", "    private readonly HandleCell _handle;\n"]
        if has_opts:
            fields.append(f"    private readonly {opts_ty} _options;\n")
        if created_ty:
            fields.append(f"    private readonly {created_ty}? _created;\n")
        if f["host_engine"]:
            fields.append("    private ToolHandler? _engine;\n")
        what = f["handle_kind"] or ("uses the handle of " + str(f["owner_kind"]) if f["owner_kind"] else "has no handle")
        out.append(doc(f"The {n} class: {what}.") + f"public sealed class {n} : IDisposable, IAsyncDisposable\n{{\n{''.join(fields)}\n")
        handleless = not f["handle_kind"] and not f["uses_handle"]
        ctor_init = ["        _client = client;", "        _handle = handle;"]
        if has_opts:
            ctor_init.append("        _options = options;")
        if created_ty:
            ctor_init.append("        _created = created;")
        body = []
        if handleless:
            body.append(f"    /// <summary>A {n} of this client: it needs no handle.</summary>\n    public {n}(%%CLIENT%% client{opts_param})\n    {{\n"
                        + "\n".join(x.replace("handle;", f"new HandleCell(\"\", false, {lit(n)});") for x in ctor_init) + "\n    }\n")
        else:
            body.append(f"    private {n}(%%CLIENT%% client, HandleCell handle, {opts_ty if has_opts else 'object?'} options, {(created_ty or 'object') + '?'} created)\n    {{\n" + "\n".join(ctor_init) + "\n    }\n")
        if creator:
            rq, rs = creator["request"], creator["response"]
            hf = self.fld(rs, "handle")
            hm = member(hf["name"], rs)
            _, optional = self.field_ty(self.T[rs], hf)
            handle_expr = f'Runtime.HandleOf(response.{hm})' if optional else f"response.{hm}"
            param, default = self.request_param(rq)
            body.append(f"\n    /// <summary>Creates the handle (`{creator['op']}`) and owns it.</summary>\n    public static {n} Create(%%CLIENT%% client, {param}{opts_param})\n    {{\n{default}"
                        f"        var response = client.Call<{rs}>({lit(creator['op'])}, request);\n"
                        f"        return new {n}(client, new HandleCell({handle_expr}, true, {lit(n)}), {'options' if has_opts else 'null'}, {'response' if created_ty else 'null'});\n    }}\n\n"
                        f"    /// <summary>The async form of `Create`.</summary>\n    public static Task<{n}> CreateAsync(%%CLIENT%% client, {param}{opts_param}) =>\n        Task.Run(() => Create(client, request{', options' if has_opts else ''}));\n")
        if f["handle_kind"]:
            body.append(f"\n    /// <summary>Wraps a handle the host already holds; `Close` releases it.</summary>\n    public static {n} Attach(%%CLIENT%% client, string handle{opts_param}) =>\n"
                        f"        new(client, new HandleCell(handle, true, {lit(n)}), {'options' if has_opts else 'null'}, null);\n")
        if f["uses_handle"]:
            body.append(f"\n    /// <summary>Borrows a handle another class owns; `Close` never releases it.</summary>\n    public static {n} Borrow(%%CLIENT%% client, string handle{opts_param}) =>\n"
                        f"        new(client, new HandleCell(handle, false, {lit(n)}), {'options' if has_opts else 'null'}, null);\n")
        body.append(f"\n    /// <summary>The handle this class is bound to.</summary>\n    public string HandleId() => _handle.Id();\n\n"
                    f"    /// <summary>Releases the handle (`handle.close`) when this class owns it. Idempotent; later calls fail with Rust's `handle_closed` error.</summary>\n    public void Close() => _handle.Close();\n\n"
                    f"    /// <summary>The async form of `Close`.</summary>\n    public Task CloseAsync() => Task.Run(Close);\n\n"
                    f"    /// <summary>The async form of `Dispose`.</summary>\n    public ValueTask DisposeAsync() => new(Task.Run(Dispose));\n\n    /// <summary>Releases the handle; a failure to release is swallowed (`Close` reports it).</summary>\n    public void Dispose()\n    {{\n        try\n        {{\n            Close();\n        }}\n        catch (IshException)\n        {{\n        }}\n    }}\n")
        if f["host_engine"]:
            body.append(f"\n    /// <summary>Installs the `{f['host_engine']}` handler the methods that take one use when given none.</summary>\n    public {n} WithEngine(ToolHandler engine)\n    {{\n        _engine = engine;\n        return this;\n    }}\n")
        used = set(RESERVED_FACADE_MEMBERS)
        for p in f["properties"]:
            mf = self.fld(creator["response"], p["field"])
            base = self.cs(p["type"])
            mf_member = member(mf["name"], creator["response"])
            ret, value = base + "?", f"_created?.{mf_member}"  # every property is optional in every SDK: the creator's answer has only optional members
            pname = member(p["name"], n)
            self.claim(used, pname, n)
            body.append(f"\n    /// <summary>`{p['field']}` of the creator's answer (absent for an attached or borrowed handle).</summary>\n    public {ret} {pname}() => {value};\n")
        for m in f["methods"]:
            self.claim(used, pascal(m["name"]), n)
            body.append("\n" + self.facade_method(f, m))
        for c in f["callback_methods"]:
            self.claim(used, pascal(c["name"]), n)
            body.append("\n" + self.callback_method(f, c))
        for m in f["dynamic_handler_methods"]:
            self.claim(used, pascal(m["name"]), n)
            body.append("\n" + self.dynamic_method(f, m))
        if f["graph"]:
            body.append("\n" + self.graph_methods(f))
        out.append("".join(body).rstrip("\n") + "\n}\n\n")
        return "".join(out)

    @staticmethod
    def claim(used: set, name: str, owner: str) -> None:
        if name in used or name == owner:
            raise SystemExit(f"{owner} declares {name} twice (or as its own name)")
        used.add(name)
        used.add(name + "Async")

    def call_forms(self, name: str, rt: str | None, param: str, default: str, args: str, op: str, resp: str | None, extract: str, owner: dict | None = None,
                   fills: str = "", docs: str = "", client: str = "_client", cancellable: bool = False) -> str:
        n = pascal(name)
        rs = self.resp_ty(resp)
        c_decl = ", Cancellation? cancellation = null" if cancellable else ""
        c_arg = ", cancellation" if cancellable else ""
        a_decl = ", Cancellation? cancellation = null, CancellationToken cancellationToken = default" if cancellable else ""
        if rt is None:
            call = f"        {client}.Call<{rs}>({lit(op)}, request{c_arg});\n"
            ret, aret = "void", "Task"
        else:
            call = f"        var response = {client}.Call<{rs}>({lit(op)}, request{c_arg});\n        return {extract};\n"
            ret, aret = rt, f"Task<{rt}>"
        return (doc(docs, "    ") + f"    public {ret} {n}({param}{c_decl})\n    {{\n{default}{fills}{call}    }}\n\n"
                + (f"    /// <summary>The async form of `{n}`; cancelling `cancellationToken` cancels the Rust operation as `cancellation.Cancel()` does.</summary>\n    public async {aret} {n}Async({param}{a_decl})\n    {{\n"
                   f"        using var link = new TaskLink(cancellation, cancellationToken);\n        {'' if rt is None else 'return '}await Task.Run(() => {n}({args}, link.Cancellation)).ConfigureAwait(false);\n    }}\n" if cancellable else
                   f"    /// <summary>The async form of `{n}`.</summary>\n    public {aret} {n}Async({param}) =>\n        Task.Run(() => {n}({args}));\n"))

    def facade_method(self, f: dict, m: dict) -> str:
        rt, extract = self.result_type(m["response"], m["result"])
        if m["handlers"]:
            return self.handler_method(f, m, rt, extract)
        param, default = self.request_param(m["request"])
        return self.call_forms(m["name"], rt, param, default, "request", m["op"], m["response"], extract, f, self.fills(m["request"], m["fixed"], f), m["doc"], cancellable=bool(m.get("cancellable")))

    def handler_method(self, f: dict, m: dict, rt: str | None, extract: str) -> str:
        n = pascal(m["name"])
        rq = m["request"]
        rs = self.resp_ty(m["response"])
        handlers = m["handlers"]
        params = "".join(f", ToolHandler? {camel(h)} = null" for h in handlers)
        decl_params = "".join(f", ToolHandler? {camel(h)}" for h in handlers)
        use = "".join(f", {camel(h)}" for h in handlers)
        fills = self.fills(rq, m["fixed"], f)
        routes = ""
        for h in handlers:
            src = f"{camel(h)} ?? _engine" if f["host_engine"] == h else camel(h)
            routes += f"        var {camel(h)}Handler = {src};\n        if ({camel(h)}Handler is not null)\n        {{\n            routes[{lit(h)}] = {camel(h)}Handler.AsRoute();\n            names.Add({lit(h)});\n        }}\n"
        prepare = (f"    private Prepared {n}Prepare({rq} request{decl_params})\n    {{\n{fills}        var routes = new Dictionary<string, Route>();\n        var names = new List<string>();\n{routes}"
                   f"        return new Prepared(\"ish_ffi_call_with_completion_handlers\", %%CLIENT%%.HandlersPayload({lit(m['op'])}, request, names), routes, null, 0);\n    }}\n")
        param, default = self.request_param(rq)
        blocking_ret, async_ret = ("void", "Task") if rt is None else (rt, f"Task<{rt}>")
        tail = "" if rt is None else f"        return {extract};\n"
        decode_b = f"var response = Codec.Decode<{rs}>(_client.RunEntryCall({n}Prepare(request{use}), cancellation, false));"
        decode_a = f"var response = Codec.Decode<{rs}>(await _client.RunEntryCallAsync({n}Prepare(request{use}), cancellation, cancellationToken).ConfigureAwait(false));"
        return (doc(m["doc"], "    ") + f"    public {blocking_ret} {n}({param}{params}, Cancellation? cancellation = null)\n    {{\n{default}        {decode_b}\n{tail}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public async {async_ret} {n}Async({param}{params}, Cancellation? cancellation = null, CancellationToken cancellationToken = default)\n    {{\n{default}        {decode_a}\n{tail}    }}\n\n" + prepare)

    def callback_method(self, f: dict, c: dict) -> str:
        n = pascal(c["name"])
        rq = c["request"]
        rs = self.resp_ty(c["response"])
        rt, extract = self.result_type(c["response"], c["result"])
        entry = self.d["entries"][c["entry"].removeprefix("ish_ffi_")]
        completion = entry["completion_entry"] or c["entry"] + "_completion"
        by = (entry["dispatch"] or {}).get("by")
        reg_field = (entry["dispatch"] or {}).get("registered_field")
        reserved = [r.removeprefix("__ish_") for r in c["reserved"]]
        params = "".join(f", ToolHandler? {camel(r)} = null" for r in reserved)
        decl_params = "".join(f", ToolHandler? {camel(r)}" for r in reserved)
        use = "".join(f", {camel(r)}" for r in reserved)
        fills = self.fills(rq, {}, f)
        reg = ""
        if reg_field and self.has_key(rq, reg_field):
            reg = "        var names = new List<string>();\n"
            if by and self.has_key(rq, by):
                byname = self.mname(rq, by)
                text = f"request.{byname}" if self.fld(rq, by)["type"]["k"] == "string" else f"request.{byname}?.Value"
                reg += f"        var primary = {text};\n        if (primary is not null)\n        {{\n            names.Add(primary);\n        }}\n"
            for r in reserved:
                reg += f"        if ({camel(r)} is not null)\n        {{\n            names.Add(\"__ish_{r}\");\n        }}\n"
            reg += f"        request.{self.mname(rq, reg_field)} = names;\n"
        routes = "        var routes = new Dictionary<string, Route>();\n" + "".join(
            f"        if ({camel(r)} is not null)\n        {{\n            routes[\"__ish_{r}\"] = {camel(r)}.AsRoute();\n        }}\n" for r in reserved)
        prepare = (f"    private Prepared {n}Prepare({rq} request, ToolHandler handler{decl_params})\n    {{\n{fills}{reg}{routes}"
                   f"        return new Prepared({lit(completion)}, Codec.Encode(request), routes, handler.AsRoute(), 0);\n    }}\n")
        blocking_ret, async_ret = ("void", "Task") if rt is None else (rt, f"Task<{rt}>")
        tail = "" if rt is None else f"        return {extract};\n"
        return (doc(f"Runs the host callback entry point `{c['entry']}`: the request, the host handler that serves every callback and the cancellation token.", "    ")
                + f"    public {blocking_ret} {n}({rq} request, ToolHandler handler{params}, Cancellation? cancellation = null)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(_client.RunEntryCall({n}Prepare(request, handler{use}), cancellation, false));\n{tail}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public async {async_ret} {n}Async({rq} request, ToolHandler handler{params}, Cancellation? cancellation = null, CancellationToken cancellationToken = default)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(await _client.RunEntryCallAsync({n}Prepare(request, handler{use}), cancellation, cancellationToken).ConfigureAwait(false));\n{tail}    }}\n\n" + prepare)

    def dynamic_method(self, f: dict, m: dict) -> str:
        n = pascal(m["name"])
        rq = m["request"]
        rs = self.resp_ty(m["response"])
        rt, extract = self.result_type(m["response"], m["result"])
        fills = self.fills(rq, {}, f)
        prepare = (f"    private Prepared {n}Prepare({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers)\n    {{\n{fills}"
                   "        var names = handlers.Keys.ToList();\n"
                   "        var routes = handlers.ToDictionary(h => h.Key, h => h.Value.AsRoute());\n"
                   f"        return new Prepared(\"ish_ffi_call_with_completion_handlers\", %%CLIENT%%.HandlersPayload({lit(m['op'])}, request, names), routes, null, 0);\n    }}\n")
        blocking_ret, async_ret = ("void", "Task") if rt is None else (rt, f"Task<{rt}>")
        tail = "" if rt is None else f"        return {extract};\n"
        return (doc(f"Runs `{m['op']}` with one host handler per registered name (the names `Register` answered).", "    ")
                + f"    public {blocking_ret} {n}({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, Cancellation? cancellation = null)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(_client.RunEntryCall({n}Prepare(request, handlers), cancellation, false));\n{tail}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public async {async_ret} {n}Async({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, Cancellation? cancellation = null, CancellationToken cancellationToken = default)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(await _client.RunEntryCallAsync({n}Prepare(request, handlers), cancellation, cancellationToken).ConfigureAwait(false));\n{tail}    }}\n\n" + prepare)

    def graph_methods(self, f: dict) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        fills = self.fills(rq, {}, f)
        vfills = self.fills(vrq, {}, f)
        reg = self.mname(rq, "registered_handlers")
        completion = self.d["entries"][g["run_entry"].removeprefix("ish_ffi_")]["completion_entry"] or g["run_entry"] + "_completion"
        vparam, vdefault = self.request_param(vrq)
        return (f"    /// <summary>Validates a graph definition or a graph builder handle (`{g['validate_op']}`).</summary>\n    public {vrs} ValidateGraph({vparam})\n    {{\n{vdefault}{vfills}"
                f"        return _client.Call<{vrs}>({lit(g['validate_op'])}, request);\n    }}\n\n"
                f"    /// <summary>The async form of `ValidateGraph`.</summary>\n    public Task<{vrs}> ValidateGraphAsync({vparam}) =>\n        Task.Run(() => ValidateGraph(request));\n\n"
                f"    /// <summary>Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation token.</summary>\n"
                f"    public {rs} RunGraph({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, ToolHandler? fallback = null, Cancellation? cancellation = null) =>\n"
                f"        Codec.Decode<{rs}>(_client.RunEntryCall(RunGraphPrepare(request, handlers, fallback), cancellation, false));\n\n"
                f"    /// <summary>The async form of `RunGraph`.</summary>\n    public async Task<{rs}> RunGraphAsync({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, ToolHandler? fallback = null, Cancellation? cancellation = null, CancellationToken cancellationToken = default) =>\n"
                f"        Codec.Decode<{rs}>(await _client.RunEntryCallAsync(RunGraphPrepare(request, handlers, fallback), cancellation, cancellationToken).ConfigureAwait(false));\n\n"
                f"    private Prepared RunGraphPrepare({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, ToolHandler? fallback)\n    {{\n{fills}"
                f"        if (fallback is null)\n        {{\n            request.{reg} = handlers.Keys.ToList();\n        }}\n"
                f"        var routes = handlers.ToDictionary(h => h.Key, h => h.Value.AsRoute());\n"
                f"        return new Prepared({lit(completion)}, Codec.Encode(request), routes, fallback?.AsRoute(), 0);\n    }}\n")

    def facades_cs(self) -> str:
        return BANNER + USINGS + "".join(self.facade_cs(f) for f in self.d["facades"].values())

    # ---- entry classes (fleet, HTTP server), the persistence connector and the agent entry points ----
    def entry_class_cs(self, c: dict) -> tuple[str, str]:
        """(the class, its open methods on the client)."""
        n = c["name"]
        h = c["handlers"]
        names_field = self.fld(c["request"], h["names_field"])
        names_ty = names_field["type"]["of"]
        creator_resp = c["response"]
        hf = self.fld(creator_resp, "handle")
        hm = member(hf["name"], creator_resp)
        _, optional = self.field_ty(self.T[creator_resp], hf)
        handle_expr = f'Runtime.HandleOf(response.{hm})' if optional else f"response.{hm}"
        owner = {"handle_field": "handle", "constructor_fields": [], "request_defaults": []}
        methods = []
        for m in c["methods"]:
            rt, extract = self.result_type(m["response"], m["result"])
            param, default = self.request_param(m["request"])
            methods.append("\n" + self.call_forms(m["name"], rt, param, default, "request", m["op"], m["response"], extract, owner, self.fills(m["request"], {}, owner), m["doc"]))
        names = (f"handlers.Keys.ToList()" if names_ty["k"] == "string"
                 else f"handlers.Keys.Select(k => new {names_ty['name']}(k)).ToList()")
        names_member = member(names_field["name"], c["request"])
        cls = (doc(c["doc"]) + f"public sealed class {n} : IDisposable, IAsyncDisposable\n{{\n    private readonly %%CLIENT%% _client;\n    private readonly HandleCell _handle;\n    private readonly {creator_resp} _opened;\n\n"
               f"    internal {n}(%%CLIENT%% client, HandleCell handle, {creator_resp} opened)\n    {{\n        _client = client;\n        _handle = handle;\n        _opened = opened;\n    }}\n\n"
               f"    /// <summary>The typed answer of the open call, as Rust answered it.</summary>\n    public {creator_resp} Opened() => _opened;\n\n"
               f"    /// <summary>The handle of the opened object.</summary>\n    public string HandleId() => _handle.Id();\n\n"
               f"    /// <summary>Releases the handle (`handle.close`); Rust ends the host session with its closed notice. Idempotent.</summary>\n    public void Close() => _handle.Close();\n\n"
               f"    /// <summary>The async form of `Close`.</summary>\n    public Task CloseAsync() => Task.Run(Close);\n\n"
               f"    /// <summary>The async form of `Dispose`.</summary>\n    public ValueTask DisposeAsync() => new(Task.Run(Dispose));\n\n    /// <summary>Releases the handle; a failure to release is swallowed (`Close` reports it).</summary>\n    public void Dispose()\n    {{\n        try\n        {{\n            Close();\n        }}\n        catch (IshException)\n        {{\n        }}\n    }}\n"
               + "".join(methods).rstrip("\n") + "\n}\n\n")
        opener = (f"    /// <summary>{c['doc']} The handlers' names are the request's `{h['names_field']}`.</summary>\n    public {n} {pascal(c['open'])}({c['request']} request, IReadOnlyDictionary<string, ToolHandler> handlers)\n    {{\n"
                  f"        RequireOpen();\n        request.{names_member} = {names};\n"
                  f"        var session = new Session(null, ToolHandler.Table(handlers), true, {lit(c['close_notice'])});\n"
                  f"        var response = Runtime.Opened<{creator_resp}>(Runtime.OpenRetained({lit(c['entry'])}, Codec.Encode(request), session), session);\n"
                  f"        return new {n}(this, new HandleCell({handle_expr}, true, {lit(n)}), response);\n    }}\n\n"
                  f"    /// <summary>The async form of `{pascal(c['open'])}`.</summary>\n    public Task<{n}> {pascal(c['open'])}Async({c['request']} request, IReadOnlyDictionary<string, ToolHandler> handlers) =>\n        Task.Run(() => {pascal(c['open'])}(request, handlers));\n\n")
        return cls, opener

    def connector_cs(self) -> str:
        c = self.d["connector"]
        rq = c["request"]
        resp = self.d["entries"][c["spec_entry"].removeprefix("ish_ffi_")]["response"]
        hf = self.fld(resp, "handle")
        hm = member(hf["name"], resp)
        _, optional = self.field_ty(self.T[resp], hf)
        handle_expr = f'Runtime.HandleOf(response.{hm})' if optional else f"response.{hm}"
        n = pascal(c["open"])
        return (f"    /// <summary>{c['doc']}</summary>\n    public PersistenceStore {n}({rq} request, StorageHandler storage, StorageCloseHandler? storageClose = null)\n    {{\n        RequireOpen();\n"
                f"        var routes = new Dictionary<string, Route> {{ [\"__ish_storage\"] = storage.AsRoute() }};\n"
                f"        var session = new Session(routes, null, true, {lit(c['close_notice'])});\n"
                f"        if (storageClose is not null)\n        {{\n            session.OnClosed(() => Task.Run(() =>\n            {{\n                try\n                {{\n                    storageClose.Work(new Cancellation()).GetAwaiter().GetResult();\n                }}\n                catch\n                {{\n                }}\n            }}));\n        }}\n"
                f"        var response = Runtime.Opened<{resp}>(Runtime.OpenRetained({lit(c['entry'])}, Codec.Encode(request), session), session);\n"
                f"        return PersistenceStore.Attach(this, {handle_expr});\n    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public Task<PersistenceStore> {n}Async({rq} request, StorageHandler storage, StorageCloseHandler? storageClose = null) =>\n        Task.Run(() => {n}(request, storage, storageClose));\n\n")

    def agent_cs(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        mask_table = "".join(
            f"            ({f['mask']}u, {lit(f['callback'])}, handlers.{pascal(f['name'])}?.AsRoute()),\n"
            for f in ah["fields"] if f.get("mask"))
        classes, openers = [], []
        for c in self.d["entry_classes"]:
            cls, opener = self.entry_class_cs(c)
            classes.append(cls)
            openers.append(opener)
        event_ty = self.cs(self.fld("AgentStreamAdvanceResponse", "event")["type"])
        compose = tpl((HERE / "csharp" / "Compose.cs").read_text(encoding="utf-8"), mask_table=mask_table)
        return (BANNER + USINGS + f'''public sealed partial class %%CLIENT%%
{{
{compose}
    /// <summary>Runs the agent (`agent.run`): the request, the handlers and the cancellation token.</summary>
    public AgentRunResponse AgentRun(AgentRunRequest request, AgentHandlers handlers, Cancellation? cancellation = null)
    {{
        RequireOpen();
        var (composed, routes, mask) = ComposeAgent(request, handlers, cancellation);
        return Codec.Decode<AgentRunResponse>(RunEntryCall(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancellation, false));
    }}

    /// <summary>The async form of `AgentRun`.</summary>
    public async Task<AgentRunResponse> AgentRunAsync(AgentRunRequest request, AgentHandlers handlers, Cancellation? cancellation = null, CancellationToken cancellationToken = default)
    {{
        RequireOpen();
        var (composed, routes, mask) = await Task.Run(() => ComposeAgent(request, handlers, cancellation)).ConfigureAwait(false);
        return Codec.Decode<AgentRunResponse>(await RunEntryCallAsync(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancellation, cancellationToken).ConfigureAwait(false));
    }}

    private AgentStream OpenAgentStream(AgentRunRequest request, AgentHandlers handlers, Cancellation? cancel, bool allowAsync, CancellationToken cancellationToken = default)
    {{
        RequireOpen();
        var opened = Call<AgentStreamOpenResponse>("agent.stream.open", new AgentStreamOpenRequest(), cancel);
        var id = Runtime.HandleOf(opened.Stream);
        var (composed, routes, mask) = ComposeAgent(request, handlers, cancel);
        var node = JsonNode.Parse(composed)!.AsObject();
        node["stream_handle"] = id;
        var session = new Session(routes, null, allowAsync);
        // The run holds a token only when the caller gave one (a Cancellation or a cancellable host task token), as in every SDK; the stream's end releases it.
        var link = new TaskLink(cancel, cancellationToken);
        var done = Runtime.RunEntryAsync("ish_ffi_agent_run_completion_v2", node.ToJsonString(), session, link.Cancellation, Runtime.StreamMask(mask, allowAsync));
        return new AgentStream(this, new HandleCell(id, true, "the stream"), session, done, link);
    }}

    /// <summary>Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull.</summary>
    public AgentStream AgentStream(AgentRunRequest request, AgentHandlers handlers, Cancellation? cancellation = null) =>
        OpenAgentStream(request, handlers, cancellation, false);

    /// <summary>The async form of `AgentStream`.</summary>
    public Task<AgentStream> AgentStreamAsync(AgentRunRequest request, AgentHandlers handlers, Cancellation? cancellation = null, CancellationToken cancellationToken = default) =>
        Task.Run(() => OpenAgentStream(request, handlers, cancellation, true, cancellationToken));

{"".join(openers)}{self.connector_cs().rstrip(chr(10))}
}}

/// <summary>The answer of `agent.stream.result`: the run's response, absent after an early stop.</summary>
internal sealed record StreamResultReply
{{
    [JsonPropertyName("result")]
    public JsonElement? Result {{ get; set; }}
}}

/// <summary>One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration, `Result` and `Close`.</summary>
public sealed class AgentStream : IEnumerable<{event_ty}>, IAsyncEnumerable<{event_ty}>, IDisposable, IAsyncDisposable
{{
    private readonly %%CLIENT%% _client;
    private readonly HandleCell _stream;
    private readonly Session _session;
    private readonly Task<string> _done;
    private readonly TaskLink _link;
    private int _ended;
    private int _finished;

    internal AgentStream(%%CLIENT%% client, HandleCell stream, Session session, Task<string> done, TaskLink link)
    {{
        _client = client;
        _stream = stream;
        _session = session;
        _done = done;
        _link = link;
    }}

    /// <summary>The stream's run is over (its last event, its error, its result or its close): the host task's registration and the token the stream owns are released.</summary>
    private void Finish()
    {{
        if (Interlocked.Exchange(ref _finished, 1) != 0) return;
        _link.Dispose();
    }}

    /// <summary>Takes the next event; null at the end (`agent.stream.advance`).</summary>
    public {event_ty}? Next()
    {{
        try
        {{
            var response = _client.Call<AgentStreamAdvanceResponse>("agent.stream.advance", new AgentStreamAdvanceRequest {{ Stream = _stream.OpenStream() }}, session: _session);
            if (response.Event is null) Volatile.Write(ref _ended, 1);
            if (response.Event is null) Finish();
            return response.Event;
        }}
        catch
        {{
            Finish();
            throw;
        }}
    }}

    /// <summary>The async form of `Next`.</summary>
    public Task<{event_ty}?> NextAsync() => Task.Run(Next);

    /// <summary>Adds `n` to the outstanding demand (`agent.stream.demand`).</summary>
    public AgentStreamDemandResponse Request(long n) =>
        _client.Call<AgentStreamDemandResponse>("agent.stream.demand", new AgentStreamDemandRequest {{ Stream = _stream.OpenStream(), N = n }});

    /// <summary>The async form of `Request`.</summary>
    public Task<AgentStreamDemandResponse> RequestAsync(long n) => Task.Run(() => Request(n));

    /// <summary>Waits for the run and returns its response; null after an early stop (`agent.stream.result`).</summary>
    public AgentRunResponse? Result()
    {{
        try
        {{
            var response = _client.Call<StreamResultReply>("agent.stream.result", new AgentStreamResultRequest {{ Stream = _stream.OpenStream() }}, session: _session);
            return response.Result is null ? null : Codec.Decode<AgentRunResponse>(response.Result.Value);
        }}
        finally
        {{
            Finish();
        }}
    }}

    /// <summary>The async form of `Result`.</summary>
    public Task<AgentRunResponse?> ResultAsync() => Task.Run(Result);

    /// <summary>Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.</summary>
    public void Close()
    {{
        try
        {{
            if (!_stream.IsClosed) _client.Call<AgentStreamCloseResponse>("agent.stream.close", new AgentStreamCloseRequest {{ Stream = _stream.Id() }});
        }}
        finally
        {{
            // Rust's error (if any) still surfaces; the local handle and token are released either way.
            Finish();
            _stream.Close();
        }}
    }}

    /// <summary>The async form of `Close`.</summary>
    public Task CloseAsync() => Task.Run(Close);

    /// <summary>The async form of `Dispose`.</summary>
    public ValueTask DisposeAsync() => new(Task.Run(Dispose));

    /// <summary>Releases the stream; a failure to release is swallowed (`Close` reports it).</summary>
    public void Dispose()
    {{
        try
        {{
            Close();
        }}
        catch (IshException)
        {{
        }}
    }}

    /// <summary>Synchronous iteration: calls `Next` until the end.</summary>
    public IEnumerator<{event_ty}> GetEnumerator()
    {{
        while (Volatile.Read(ref _ended) == 0)
        {{
            var item = Next();
            if (item is null) yield break;
            yield return item;
        }}
    }}

    System.Collections.IEnumerator System.Collections.IEnumerable.GetEnumerator() => GetEnumerator();

    /// <summary>Asynchronous iteration: calls `NextAsync` until the end.</summary>
    async IAsyncEnumerator<{event_ty}> IAsyncEnumerable<{event_ty}>.GetAsyncEnumerator(CancellationToken cancellationToken)
    {{
        using var linked = cancellationToken.CanBeCanceled ? cancellationToken.Register(() => Task.Run(Close)) : default;
        while (Volatile.Read(ref _ended) == 0)
        {{
            var item = await NextAsync().ConfigureAwait(false);
            if (item is null) yield break;
            yield return item;
        }}
    }}
}}

''' + "".join(classes).rstrip("\n") + "\n")
