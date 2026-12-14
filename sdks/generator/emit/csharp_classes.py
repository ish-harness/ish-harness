"""C# emission of the classes: facades, entry classes, the agent entry points and the stream."""

from __future__ import annotations

from csharp_util import BANNER, camel, doc, lit, member, pascal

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
        """Statements that fill the handle, the fixed members and the constructor values of one request."""
        lines = []
        if request_type is None:
            return ""
        if owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]):
            lines.append(f"request = request with {{ {self.mname(request_type, owner['handle_field'])} = _handle.Id() }};")
        for key, value in fixed.items():
            lines.append(f"request = request with {{ {self.mname(request_type, key)} = {self.literal(request_type, key, value)} }};")
        for item in owner.get("constructor_fields", []) + owner.get("request_defaults", []):
            if self.has_key(request_type, item["key"]):
                m = self.mname(request_type, item["key"])
                o = pascal(item["name"])
                f = self.fld(request_type, item["key"])
                value = f"_options.{o}"
                if self.opt_ty(item["type"]) == "string" and f["type"]["k"] != "string":
                    value = f"Codec.Enum<{f['type']['name']}>(_options.{o})"
                lines.append(f"request = request with {{ {m} = Codec.Or(request.{m}, {value}) }};")
        return "".join(f"{indent}{line}\n" for line in lines)

    def request_param(self, rq: str | None, last_required: bool = False) -> tuple[str, str]:
        """(parameter text, statement that defaults it): a request with no required member may be left out."""
        t = rq or "JsonElement"
        if rq and not last_required and self.optional_request(rq):
            return f"{t}? request = null", f"        request ??= new {t}();\n"
        return f"{t} request", ""

    # ---- facades ----
    def facade_cs(self, f: dict) -> str:
        n = f["name"]
        has_opts = bool(f["constructor_fields"] or f["request_defaults"])
        opt_items = f["constructor_fields"] + f["request_defaults"]
        creator = f["creator"]
        out = []
        if has_opts:
            fields = "".join(f"    public {self.opt_ty(i['type'])}? {pascal(i['name'])} {{ get; init; }}\n\n" for i in opt_items)
            out.append(f"/// <summary>Values the constructor of `{n}` carries and a request that leaves them unset gets.</summary>\npublic sealed record {n}Options\n{{\n{fields.rstrip(chr(10))}\n}}\n\n")
        opts_ty = f"{n}Options"
        opts_param = f", {opts_ty}? options = null" if has_opts else ""
        created_ty = creator["response"] if f["properties"] else None
        fields = ["    private readonly IshClient _client;\n", "    private readonly HandleCell _handle;\n"]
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
            ctor_init.append(f"        _options = options ?? new {opts_ty}();")
        if created_ty:
            ctor_init.append("        _created = created;")
        body = []
        if handleless:
            body.append(f"    /// <summary>A {n} of this client: it needs no handle.</summary>\n    public {n}(IshClient client{opts_param})\n    {{\n"
                        + "\n".join(x.replace("handle;", f"new HandleCell(\"\", false, {lit(n)});") for x in ctor_init) + "\n    }\n")
        else:
            body.append(f"    private {n}(IshClient client, HandleCell handle, {opts_ty + '?' if has_opts else 'object?'} options, {(created_ty or 'object') + '?'} created)\n    {{\n" + "\n".join(ctor_init) + "\n    }\n")
        if creator:
            rq, rs = creator["request"], creator["response"]
            hf = self.fld(rs, "handle")
            hm = member(hf["name"], rs)
            _, optional = self.field_ty(self.T[rs], hf)
            handle_expr = f'response.{hm} ?? Errors.Host<string>(null, "the creator answered no handle")' if optional else f"response.{hm}"
            param, default = self.request_param(rq, False)
            body.append(f"\n    /// <summary>Creates the handle (`{creator['op']}`) and owns it.</summary>\n    public static {n} Create(IshClient client, {param}{opts_param}, CancellationToken cancellationToken = default)\n    {{\n{default}"
                        f"        var response = client.Call<{rs}>({lit(creator['op'])}, request, cancellationToken);\n"
                        f"        return new {n}(client, new HandleCell({handle_expr}, true, {lit(n)}), {'options' if has_opts else 'null'}, {'response' if created_ty else 'null'});\n    }}\n\n"
                        f"    /// <summary>The async form of `Create`.</summary>\n    public static Task<{n}> CreateAsync(IshClient client, {param}{opts_param}, CancellationToken cancellationToken = default) =>\n        Task.Run(() => Create(client, request{', options' if has_opts else ''}, cancellationToken));\n")
        if f["handle_kind"]:
            body.append(f"\n    /// <summary>Wraps a handle the host already holds; `Close` releases it.</summary>\n    public static {n} Attach(IshClient client, string handle{opts_param}) =>\n"
                        f"        new(client, new HandleCell(handle, true, {lit(n)}), {'options' if has_opts else 'null'}, null);\n")
        if f["uses_handle"]:
            body.append(f"\n    /// <summary>Borrows a handle another class owns; `Close` never releases it.</summary>\n    public static {n} Borrow(IshClient client, string handle{opts_param}) =>\n"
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
            ft, _ = self.field_ty(self.T[creator["response"]], mf)
            ret = ft if ft.endswith("?") else ft + "?"
            pname = member(p["name"], n)
            self.claim(used, pname, n)
            body.append(f"\n    /// <summary>`{p['field']}` of the creator's answer (absent for an attached or borrowed handle).</summary>\n    public {ret} {pname} => _created?.{member(mf['name'], creator['response'])};\n")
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
                   fills: str = "", docs: str = "", client: str = "_client") -> str:
        n = pascal(name)
        rs = self.resp_ty(resp)
        if rt is None:
            call = f"        {client}.Call<{rs}>({lit(op)}, request, cancellationToken);\n"
            ret, aret = "void", "Task"
        else:
            call = f"        var response = {client}.Call<{rs}>({lit(op)}, request, cancellationToken);\n        return {extract};\n"
            ret, aret = rt, f"Task<{rt}>"
        return (doc(docs, "    ") + f"    public {ret} {n}({param}, CancellationToken cancellationToken = default)\n    {{\n{default}{fills}{call}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public {aret} {n}Async({param}, CancellationToken cancellationToken = default) =>\n        Task.Run(() => {n}({args}, cancellationToken));\n")

    def facade_method(self, f: dict, m: dict) -> str:
        rt, extract = self.result_type(m["response"], m["result"])
        if m["handlers"]:
            return self.handler_method(f, m, rt, extract)
        param, default = self.request_param(m["request"])
        return self.call_forms(m["name"], rt, param, default, "request", m["op"], m["response"], extract, f, self.fills(m["request"], m["fixed"], f), m["doc"])

    def handler_method(self, f: dict, m: dict, rt: str | None, extract: str) -> str:
        n = pascal(m["name"])
        rq = m["request"]
        rs = self.resp_ty(m["response"])
        handlers = m["handlers"]
        params = "".join(f", ToolHandler? {camel(h)} = null" for h in handlers)
        decl_params = "".join(f", ToolHandler? {camel(h)}" for h in handlers)
        use = "".join(f", {camel(h)}" for h in handlers)
        fills = self.fills(rq, m["fixed"], f)
        clear = f"        request = request with {{ {self.mname(rq, 'registered_handlers')} = null }};\n" if self.has_key(rq, "registered_handlers") else ""
        routes = ""
        for h in handlers:
            src = f"({camel(h)} ?? _engine)" if f["host_engine"] == h else camel(h)
            routes += f"        if ({src} is {{ }} {camel(h)}Handler)\n        {{\n            routes[{lit(h)}] = {camel(h)}Handler.AsRoute();\n            names.Add({lit(h)});\n        }}\n"
        prepare = (f"    private Prepared {n}Prepare({rq} request{decl_params})\n    {{\n{fills}{clear}        var routes = new Dictionary<string, Route>();\n        var names = new List<string>();\n{routes}"
                   f"        return new Prepared(\"ish_ffi_call_with_completion_handlers\", IshClient.HandlersPayload({lit(m['op'])}, request, names), routes, null, 0);\n    }}\n")
        param, default = self.request_param(rq)
        blocking_ret, async_ret = ("void", "Task") if rt is None else (rt, f"Task<{rt}>")
        tail = "" if rt is None else f"        return {extract};\n"
        decode_b = f"var response = Codec.Decode<{rs}>(_client.RunEntryCall({n}Prepare(request{use}), cancellationToken, false));"
        decode_a = f"var response = Codec.Decode<{rs}>(await _client.RunEntryCallAsync({n}Prepare(request{use}), cancellationToken).ConfigureAwait(false));"
        return (doc(m["doc"], "    ") + f"    public {blocking_ret} {n}({param}{params}, CancellationToken cancellationToken = default)\n    {{\n{default}        {decode_b}\n{tail}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public async {async_ret} {n}Async({param}{params}, CancellationToken cancellationToken = default)\n    {{\n{default}        {decode_a}\n{tail}    }}\n\n" + prepare)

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
                reg += f"        if ({text} is {{ }} primary)\n        {{\n            names.Add(primary);\n        }}\n"
            for r in reserved:
                reg += f"        if ({camel(r)} is not null)\n        {{\n            names.Add(\"__ish_{r}\");\n        }}\n"
            reg += f"        request = request with {{ {self.mname(rq, reg_field)} = names }};\n"
        routes = "        var routes = new Dictionary<string, Route>();\n" + "".join(
            f"        if ({camel(r)} is not null)\n        {{\n            routes[\"__ish_{r}\"] = {camel(r)}.AsRoute();\n        }}\n" for r in reserved)
        prepare = (f"    private Prepared {n}Prepare({rq} request, ToolHandler handler{decl_params})\n    {{\n{fills}{reg}{routes}"
                   f"        return new Prepared({lit(completion)}, Codec.Encode(request), routes, handler.AsRoute(), 0);\n    }}\n")
        blocking_ret, async_ret = ("void", "Task") if rt is None else (rt, f"Task<{rt}>")
        tail = "" if rt is None else f"        return {extract};\n"
        return (doc(f"Runs the host callback entry point `{c['entry']}`: the request, the host handler that serves every callback and the cancellation token.", "    ")
                + f"    public {blocking_ret} {n}({rq} request, ToolHandler handler{params}, CancellationToken cancellationToken = default)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(_client.RunEntryCall({n}Prepare(request, handler{use}), cancellationToken, false));\n{tail}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public async {async_ret} {n}Async({rq} request, ToolHandler handler{params}, CancellationToken cancellationToken = default)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(await _client.RunEntryCallAsync({n}Prepare(request, handler{use}), cancellationToken).ConfigureAwait(false));\n{tail}    }}\n\n" + prepare)

    def dynamic_method(self, f: dict, m: dict) -> str:
        n = pascal(m["name"])
        rq = m["request"]
        rs = self.resp_ty(m["response"])
        rt, extract = self.result_type(m["response"], m["result"])
        fills = self.fills(rq, {}, f)
        prepare = (f"    private Prepared {n}Prepare({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers)\n    {{\n{fills}"
                   "        var names = handlers.Keys.OrderBy(k => k, StringComparer.Ordinal).ToList();\n"
                   "        var routes = handlers.ToDictionary(h => h.Key, h => h.Value.AsRoute());\n"
                   f"        return new Prepared(\"ish_ffi_call_with_completion_handlers\", IshClient.HandlersPayload({lit(m['op'])}, request, names), routes, null, 0);\n    }}\n")
        blocking_ret, async_ret = ("void", "Task") if rt is None else (rt, f"Task<{rt}>")
        tail = "" if rt is None else f"        return {extract};\n"
        return (doc(f"Runs `{m['op']}` with one host handler per registered name (the names `Register` answered).", "    ")
                + f"    public {blocking_ret} {n}({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, CancellationToken cancellationToken = default)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(_client.RunEntryCall({n}Prepare(request, handlers), cancellationToken, false));\n{tail}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public async {async_ret} {n}Async({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, CancellationToken cancellationToken = default)\n    {{\n"
                f"        var response = Codec.Decode<{rs}>(await _client.RunEntryCallAsync({n}Prepare(request, handlers), cancellationToken).ConfigureAwait(false));\n{tail}    }}\n\n" + prepare)

    def graph_methods(self, f: dict) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        fills = self.fills(rq, {}, f)
        vfills = self.fills(vrq, {}, f)
        reg = self.mname(rq, "registered_handlers")
        completion = self.d["entries"][g["run_entry"].removeprefix("ish_ffi_")]["completion_entry"] or g["run_entry"] + "_completion"
        vparam, vdefault = self.request_param(vrq)
        return (f"    /// <summary>Validates a graph definition or a graph builder handle (`{g['validate_op']}`).</summary>\n    public {vrs} ValidateGraph({vparam}, CancellationToken cancellationToken = default)\n    {{\n{vdefault}{vfills}"
                f"        return _client.Call<{vrs}>({lit(g['validate_op'])}, request, cancellationToken);\n    }}\n\n"
                f"    /// <summary>The async form of `ValidateGraph`.</summary>\n    public Task<{vrs}> ValidateGraphAsync({vparam}, CancellationToken cancellationToken = default) =>\n        Task.Run(() => ValidateGraph(request, cancellationToken));\n\n"
                f"    /// <summary>Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation token.</summary>\n"
                f"    public {rs} RunGraph({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, ToolHandler? fallback = null, CancellationToken cancellationToken = default) =>\n"
                f"        Codec.Decode<{rs}>(_client.RunEntryCall(RunGraphPrepare(request, handlers, fallback), cancellationToken, false));\n\n"
                f"    /// <summary>The async form of `RunGraph`.</summary>\n    public async Task<{rs}> RunGraphAsync({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, ToolHandler? fallback = null, CancellationToken cancellationToken = default) =>\n"
                f"        Codec.Decode<{rs}>(await _client.RunEntryCallAsync(RunGraphPrepare(request, handlers, fallback), cancellationToken).ConfigureAwait(false));\n\n"
                f"    private Prepared RunGraphPrepare({rq} request, IReadOnlyDictionary<string, ToolHandler> handlers, ToolHandler? fallback)\n    {{\n{fills}"
                f"        if (fallback is null)\n        {{\n            request = request with {{ {reg} = handlers.Keys.OrderBy(k => k, StringComparer.Ordinal).ToList() }};\n        }}\n"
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
        handle_expr = f'response.{hm} ?? Errors.Host<string>(null, "the open call answered no handle")' if optional else f"response.{hm}"
        owner = {"handle_field": "handle", "constructor_fields": [], "request_defaults": []}
        methods = []
        for m in c["methods"]:
            rt, extract = self.result_type(m["response"], m["result"])
            param, default = self.request_param(m["request"])
            methods.append("\n" + self.call_forms(m["name"], rt, param, default, "request", m["op"], m["response"], extract, owner, self.fills(m["request"], {}, owner), m["doc"]))
        fixed = ""
        if h.get("fixed"):
            allowed = ", ".join(lit(x) for x in h["fixed"])
            fixed = f"        foreach (var name in handlers.Keys)\n        {{\n            if (Array.IndexOf(new[] {{ {allowed} }}, name) < 0) Runtime.Require<int>(\"handler\", \"not_registered\", name);\n        }}\n"
        listed = ".Where(k => Array.IndexOf(new[] { " + ", ".join(lit(x) for x in h["unlisted"]) + " }, k) < 0)" if h.get("unlisted") else ""
        names = (f"handlers.Keys{listed}.OrderBy(k => k, StringComparer.Ordinal).ToList()" if names_ty["k"] == "string"
                 else f"handlers.Keys{listed}.OrderBy(k => k, StringComparer.Ordinal).Select(k => new {names_ty['name']}(k)).ToList()")
        names_member = member(names_field["name"], c["request"])
        cls = (doc(c["doc"]) + f"public sealed class {n} : IDisposable, IAsyncDisposable\n{{\n    private readonly IshClient _client;\n    private readonly HandleCell _handle;\n\n"
               f"    internal {n}(IshClient client, HandleCell handle)\n    {{\n        _client = client;\n        _handle = handle;\n    }}\n\n"
               f"    /// <summary>The handle of the opened object.</summary>\n    public string HandleId() => _handle.Id();\n\n"
               f"    /// <summary>Releases the handle (`handle.close`); Rust ends the host session with its closed notice. Idempotent.</summary>\n    public void Close() => _handle.Close();\n\n"
               f"    /// <summary>The async form of `Close`.</summary>\n    public Task CloseAsync() => Task.Run(Close);\n\n"
               f"    /// <summary>The async form of `Dispose`.</summary>\n    public ValueTask DisposeAsync() => new(Task.Run(Dispose));\n\n    /// <summary>Releases the handle; a failure to release is swallowed (`Close` reports it).</summary>\n    public void Dispose()\n    {{\n        try\n        {{\n            Close();\n        }}\n        catch (IshException)\n        {{\n        }}\n    }}\n"
               + "".join(methods).rstrip("\n") + "\n}\n\n")
        opener = (f"    /// <summary>{c['doc']} The handlers' names are the request's `{h['names_field']}`.</summary>\n    public {n} {pascal(c['open'])}({c['request']} request, IReadOnlyDictionary<string, ToolHandler> handlers)\n    {{\n"
                  f"        RequireOpen();\n{fixed}        request = request with {{ {names_member} = {names} }};\n"
                  f"        var session = new Session(null, ToolHandler.Table(handlers), true, {lit(c['close_notice'])});\n"
                  f"        var response = Runtime.Opened<{creator_resp}>(Runtime.OpenRetained({lit(c['entry'])}, Codec.Encode(request), session), session);\n"
                  f"        return new {n}(this, new HandleCell({handle_expr}, true, {lit(n)}));\n    }}\n\n"
                  f"    /// <summary>The async form of `{pascal(c['open'])}`.</summary>\n    public Task<{n}> {pascal(c['open'])}Async({c['request']} request, IReadOnlyDictionary<string, ToolHandler> handlers) =>\n        Task.Run(() => {pascal(c['open'])}(request, handlers));\n\n")
        return cls, opener

    def connector_cs(self) -> str:
        c = self.d["connector"]
        rq = c["request"]
        resp = self.d["entries"][c["spec_entry"].removeprefix("ish_ffi_")]["response"]
        hf = self.fld(resp, "handle")
        hm = member(hf["name"], resp)
        _, optional = self.field_ty(self.T[resp], hf)
        handle_expr = f'response.{hm} ?? Errors.Host<string>(null, "the open call answered no handle")' if optional else f"response.{hm}"
        n = pascal(c["open"])
        return (f"    /// <summary>{c['doc']}</summary>\n    public PersistenceStore {n}({rq} request, StorageHandler storage, StorageCloseHandler? storageClose = null)\n    {{\n        RequireOpen();\n"
                f"        var routes = new Dictionary<string, Route> {{ [\"__ish_storage\"] = storage.AsRoute() }};\n"
                f"        var session = new Session(routes, null, true, {lit(c['close_notice'])});\n"
                f"        if (storageClose is not null)\n        {{\n            session.OnClosed(() => Task.Run(() =>\n            {{\n                try\n                {{\n                    storageClose.Work(CancellationToken.None).GetAwaiter().GetResult();\n                }}\n                catch\n                {{\n                }}\n            }}));\n        }}\n"
                f"        var response = Runtime.Opened<{resp}>(Runtime.OpenRetained({lit(c['entry'])}, Codec.Encode(request), session), session);\n"
                f"        return PersistenceStore.Attach(this, {handle_expr});\n    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public Task<PersistenceStore> {n}Async({rq} request, StorageHandler storage, StorageCloseHandler? storageClose = null) =>\n        Task.Run(() => {n}(request, storage, storageClose));\n\n")

    def agent_cs(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        mask_lines = "".join(
            f"        if (handlers.{pascal(f['name'])} is {{ }} {camel(f['name'])})\n        {{\n            mask |= {f['mask']};\n            routes[{lit(f['callback'])}] = {camel(f['name'])}.AsRoute();\n        }}\n"
            for f in ah["fields"] if f.get("mask"))
        classes, openers = [], []
        for c in self.d["entry_classes"]:
            cls, opener = self.entry_class_cs(c)
            classes.append(cls)
            openers.append(opener)
        event_ty = self.cs(self.fld("AgentStreamAdvanceResponse", "event")["type"])
        return (BANNER + USINGS + f'''public sealed partial class IshClient
{{
    /// <summary>Reports the handlers' facts to `agent.request.compose` and builds the table of handlers Rust's answer names.</summary>
    private (string Request, Dictionary<string, Route> Routes, uint Mask) ComposeAgent(AgentRunRequest request, AgentHandlers handlers, CancellationToken cancel)
    {{
        var primitives = new List<object>();
        var table = new List<ToolHandler>();
        var served = handlers.Tools.Select(t => ("tool", t.Descriptor.Name, (object)t.Descriptor, t.Handler))
            .Concat(handlers.Workflows.Select(w => ("workflow", w.Descriptor.Name, (object)w.Descriptor, w.Handler)))
            .Concat(handlers.HostSubagents.Select(s => ("host_subagent", s.Descriptor.Name, (object)s.Descriptor, s.Handler)));
        foreach (var (kind, name, descriptor, handler) in served)
        {{
            primitives.Add(new Dictionary<string, object?> {{ ["kind"] = kind, ["name"] = name, ["has_executor"] = true, ["descriptor"] = descriptor }});
            table.Add(handler);
        }}
        var host = new Dictionary<string, object?> {{ ["primitives"] = primitives }};
        if (handlers.HostPersistence.Count > 0) host["persistence_hooks"] = handlers.HostPersistence.Keys.OrderBy(k => k, StringComparer.Ordinal).ToList();
        var modelArguments = new List<object>();
        foreach (var (field, given) in new[] {{ ("model_provider", handlers.Model is not null), ("draft_model_provider", handlers.DraftModel is not null) }})
        {{
            if (given) modelArguments.Add(new Dictionary<string, object?> {{ ["field"] = field, ["host_provider"] = true, ["config"] = request.Model is not null }});
        }}
        if (modelArguments.Count > 0)
        {{
            host["model_arguments"] = modelArguments;
            host["model_provider_options"] = request.Model;
        }}
        RequireOpen();
        var composed = Runtime.NativeCall("agent.request.compose", Codec.Encode(new Dictionary<string, object?> {{ ["request"] = request, ["host"] = host }}), cancel);
        var order = new List<string>();
        if (composed.ValueKind == JsonValueKind.Object && composed.TryGetProperty("primitive_order", out var listed) && listed.ValueKind == JsonValueKind.Array)
        {{
            foreach (var item in listed.EnumerateArray())
            {{
                if (item.ValueKind == JsonValueKind.String) order.Add(item.GetString()!);
            }}
        }}
        var routes = new Dictionary<string, Route>();
        var subagents = new Dictionary<string, ToolHandler>();
        var tools = new Dictionary<string, ToolHandler>();
        for (var index = 0; index < table.Count && index < order.Count; index++)
        {{
            if (index < handlers.Tools.Count + handlers.Workflows.Count) tools[order[index]] = table[index];
            else subagents[order[index]] = table[index];
        }}
        foreach (var (name, handler) in tools) routes[name] = handler.AsRoute();
        if (subagents.Count > 0) routes["__ish_host_subagent"] = ToolHandler.Selected(subagents, "subagent_name", "subagent");
        if (handlers.HostPersistence.Count > 0) routes["__ish_host_persistence"] = ToolHandler.Selected(handlers.HostPersistence, "hook", "host_persistence");
        uint mask = 0;
{mask_lines}        var requestText = composed.ValueKind == JsonValueKind.Object && composed.TryGetProperty("request", out var composedRequest) ? composedRequest.GetRawText() : "null";
        return (requestText, routes, mask);
    }}

    /// <summary>Runs the agent (`agent.run`): the request, the handlers and the cancellation token.</summary>
    public AgentRunResponse AgentRun(AgentRunRequest request, AgentHandlers handlers, CancellationToken cancellationToken = default)
    {{
        RequireOpen();
        var (composed, routes, mask) = ComposeAgent(request, handlers, cancellationToken);
        return Codec.Decode<AgentRunResponse>(RunEntryCall(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancellationToken, false));
    }}

    /// <summary>The async form of `AgentRun`.</summary>
    public async Task<AgentRunResponse> AgentRunAsync(AgentRunRequest request, AgentHandlers handlers, CancellationToken cancellationToken = default)
    {{
        RequireOpen();
        var (composed, routes, mask) = await Task.Run(() => ComposeAgent(request, handlers, cancellationToken)).ConfigureAwait(false);
        return Codec.Decode<AgentRunResponse>(await RunEntryCallAsync(new Prepared("ish_ffi_agent_run_completion_v2", composed, routes, null, mask), cancellationToken).ConfigureAwait(false));
    }}

    private AgentStream OpenAgentStream(AgentRunRequest request, AgentHandlers handlers, CancellationToken cancel, bool allowAsync)
    {{
        RequireOpen();
        var opened = Call<AgentStreamOpenResponse>("agent.stream.open", new AgentStreamOpenRequest(), cancel);
        var id = opened.Stream;
        var (composed, routes, mask) = ComposeAgent(request, handlers, cancel);
        var node = JsonNode.Parse(composed)!.AsObject();
        node["stream_handle"] = id;
        var session = new Session(routes, null, allowAsync);
        var done = Runtime.RunEntryAsync("ish_ffi_agent_run_completion_v2", node.ToJsonString(), session, cancel, mask);
        return new AgentStream(this, new HandleCell(id, true, "the stream"), done);
    }}

    /// <summary>Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull.</summary>
    public AgentStream AgentStream(AgentRunRequest request, AgentHandlers handlers, CancellationToken cancellationToken = default) =>
        OpenAgentStream(request, handlers, cancellationToken, false);

    /// <summary>The async form of `AgentStream`.</summary>
    public Task<AgentStream> AgentStreamAsync(AgentRunRequest request, AgentHandlers handlers, CancellationToken cancellationToken = default) =>
        Task.Run(() => OpenAgentStream(request, handlers, cancellationToken, true));

{"".join(openers)}{self.connector_cs().rstrip(chr(10))}
}}

/// <summary>One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration, `Result` and `Close`.</summary>
public sealed class AgentStream : IEnumerable<{event_ty}>, IAsyncEnumerable<{event_ty}>, IDisposable, IAsyncDisposable
{{
    private readonly IshClient _client;
    private readonly HandleCell _stream;
    private readonly Task<string> _done;
    private int _ended;

    internal AgentStream(IshClient client, HandleCell stream, Task<string> done)
    {{
        _client = client;
        _stream = stream;
        _done = done;
    }}

    /// <summary>Takes the next event; null at the end (`agent.stream.advance`).</summary>
    public {event_ty}? Next(CancellationToken cancellationToken = default)
    {{
        var response = _client.Call<AgentStreamAdvanceResponse>("agent.stream.advance", new AgentStreamAdvanceRequest {{ Stream = _stream.OpenStream() }}, cancellationToken);
        if (response.Event is null) Volatile.Write(ref _ended, 1);
        return response.Event;
    }}

    /// <summary>The async form of `Next`.</summary>
    public Task<{event_ty}?> NextAsync(CancellationToken cancellationToken = default) => Task.Run(() => Next(cancellationToken));

    /// <summary>Adds `n` to the outstanding demand (`agent.stream.demand`).</summary>
    public AgentStreamDemandResponse Request(long n, CancellationToken cancellationToken = default) =>
        _client.Call<AgentStreamDemandResponse>("agent.stream.demand", new AgentStreamDemandRequest {{ Stream = _stream.OpenStream(), N = n }}, cancellationToken);

    /// <summary>The async form of `Request`.</summary>
    public Task<AgentStreamDemandResponse> RequestAsync(long n, CancellationToken cancellationToken = default) => Task.Run(() => Request(n, cancellationToken));

    /// <summary>Waits for the run and returns its response; null after an early stop (`agent.stream.result`).</summary>
    public AgentRunResponse? Result(CancellationToken cancellationToken = default)
    {{
        var response = _client.Call<JsonElement>("agent.stream.result", new AgentStreamResultRequest {{ Stream = _stream.OpenStream() }}, cancellationToken);
        return response.ValueKind == JsonValueKind.Object && response.TryGetProperty("result", out var result) && result.ValueKind != JsonValueKind.Null
            ? Codec.Decode<AgentRunResponse>(result) : null;
    }}

    /// <summary>The async form of `Result`.</summary>
    public Task<AgentRunResponse?> ResultAsync(CancellationToken cancellationToken = default) => Task.Run(() => Result(cancellationToken));

    /// <summary>Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.</summary>
    public void Close()
    {{
        string? id = null;
        try
        {{
            id = _stream.Id();
        }}
        catch (IshException)
        {{
        }}
        if (id is not null) _client.Call<AgentStreamCloseResponse>("agent.stream.close", new AgentStreamCloseRequest {{ Stream = id }}, default);
        _stream.Close();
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
    public async IAsyncEnumerator<{event_ty}> GetAsyncEnumerator(CancellationToken cancellationToken = default)
    {{
        while (Volatile.Read(ref _ended) == 0)
        {{
            var item = await NextAsync(cancellationToken).ConfigureAwait(false);
            if (item is null) yield break;
            yield return item;
        }}
    }}
}}

''' + "".join(classes).rstrip("\n") + "\n")
