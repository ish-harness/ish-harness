"""C# emission of the classes (api.json `classes`): handle classes, static classes, value classes, Agent, Tool and the stream.

Every class is built like `Agent`: its members are plain properties (and the named optional parameters of its constructor), the handle is created
from them on the first call that needs it (rule 19), a method takes its required members positionally and its optional members as named optional
parameters (rules 4, 16, 23), and a response with one member is returned bare (rule 5). The description decides all of that; this file only spells it.
"""

from __future__ import annotations

import re
from pathlib import Path

from csharp_util import BANNER, camel, doc, lit, member, pascal

HERE = Path(__file__).resolve().parent

USINGS = ("#nullable enable\n\nusing System.Text.Json;\nusing System.Text.Json.Nodes;\nusing System.Text.Json.Serialization;\nusing Ish.Harness.Errors;\n\nnamespace Ish.Harness;\n\n")


# `Next` and `NextAsync` of a pull stream (the agent's own and a session's events).
ENDED = """\
        if (item is null) Volatile.Write(ref _ended, 1);
        if (item is null) Finish();
"""


def next_cs(item: str, docs: str, ended: str) -> str:
    """`Next` and `NextAsync` of a pull stream, the same in every stream class; `ended` is what the class does at the end."""
    return f"""{doc(docs, "    ")}    public {item}? Next(Cancellation? cancellation = null)
    {{
        return Advance(_pulls.Enter(), cancellation);
    }}

    /// <summary>The async form of `Next`; cancelling `cancellationToken` cancels the pull as `cancellation.Cancel()` does (stream_cancelled): it then takes no event, and
    /// the next pull gets it. A task that is only no longer waited for (`WaitAsync`) goes on and owns its event: await that task again, or cancel by the token.</summary>
    public Task<{item}?> NextAsync(Cancellation? cancellation = null, CancellationToken cancellationToken = default) =>
        _pulls.TakeAsync(Advance, cancellation, cancellationToken);

    private {item}? Advance(Turn turn, Cancellation? cancellation)
    {{
        var item = _pulls.Take<{item}>(turn, cancellation);
{ended}        return item;
    }}

"""


class ClassesMixin:
    # ------------------------------------------------------------------ helpers
    def opt(self, ty: str) -> str:
        """The nullable form of a C# type."""
        return ty if ty.endswith("?") else ty + "?"

    def fn_delegate(self, signature: str, asynchronous: bool = False) -> str:
        """The C# delegate type of a public function signature (runtime.functions)."""
        fn = self.d["runtime"]["functions"]["kinds"][signature]
        params = [self.fn_param_ty(p["type"]) for p in fn["params"]]
        ret = fn["returns"]
        if asynchronous:
            task = "Task" if ret is None else f"Task<{self.fn_ret_ty(ret)}>"
            return f"Func<{', '.join(params + [task])}>"
        if ret is None:
            return f"Action<{', '.join(params)}>" if params else "Action"
        return f"Func<{', '.join(params + [self.fn_ret_ty(ret)])}>"

    def fn_param_ty(self, t: dict) -> str:
        if t["k"] == "cancellation":
            return "Cancellation"
        if t["k"] == "json":
            return "object?"
        return self.cs(t)

    def fn_ret_ty(self, t: dict) -> str:
        return "object" if t["k"] == "json" else self.cs(t)

    def host_ty(self, h: dict) -> str:
        """The C# type of a host member (a function, a list of tools, the cancellation)."""
        k = h["kind"]
        if k == "cancellation":
            return "Cancellation"
        if k == "tools":
            return f"IReadOnlyList<{self.qn(h.get('item', 'Tool'))}>"
        if k == "subagents":
            return f"IReadOnlyList<{self.qn(h.get('item', 'Subagent'))}>"
        if k == "function":
            return self.fn_delegate(h["signature"], bool(h.get("async_function")))
        if k == "functions_by_name":
            return f"IReadOnlyDictionary<string, {self.fn_delegate(h['signature'])}>"
        raise SystemExit(f"unknown host member kind {k!r}")

    def param_ty(self, p: dict) -> str:
        """The C# type of a Param (positional or option)."""
        k = p["kind"]
        if k == "member":
            return self.member_ty(p)
        if k == "cancellation":
            return "Cancellation"
        if k == "tools":
            return f"IReadOnlyList<{self.qn(p.get('item', 'Tool'))}>"
        if k == "subagents":
            return f"IReadOnlyList<{self.qn(p.get('item', 'Subagent'))}>"
        if k == "function":
            return self.fn_delegate(p["signature"], bool(p.get("async_function")))
        raise SystemExit(f"unknown param kind {k!r}")

    def value_expr(self, m: dict, name: str) -> str:
        """The wire value of a member held in the C# expression `name` (an object member is its handle id)."""
        h = m.get("handle")
        if h:
            if h.get("list"):
                return f"Core.Handles({name}, item => item.Handle())"
            return f"{name}.Handle()" if m.get("required") else f"{name}?.Handle()"
        if m.get("empty_unset"):
            return f"Core.Plain({name})"  # a plain text member: the empty string is not set and never sent (runtime.json json_codec)
        return name

    def set_param(self, body: str, p: dict, var: str) -> str:
        """The statement that sets a required parameter: left out when unset, as in every SDK, but for a required any-JSON member (`null_sent`)."""
        value = self.value_expr(p, var)
        return f"        {body}[{lit(p['key'])}] = {value};\n" if p.get("null_sent") else f"        Core.Put({body}, {lit(p['key'])}, {value});\n"

    def result_info(self, m: dict, resp: str | None) -> tuple[str | None, str]:
        """(C# return type or None for void, expression turning `response` into it)."""
        r = m["result"]
        k = r["kind"]
        if k == "ack":
            return None, ""
        if k == "whole":
            return self.cs(r["type"]), "reply_"
        if k == "object":
            cls = self.qn(r["class"])
            field = member(self.fld(resp, r["handle_field"])["name"], resp) if r.get("handle_field") else "Handle"
            target = self.classes[r["class"]]
            if target.get("constructible") is False and target.get("properties") and target["creator"]["kind"] == "operation":
                given = "".join(f", reply_.{member(self.fld(resp, p['field'])['name'], resp)}" for p in target["properties"])
                return cls, f"{cls}.Adopt(Runtime.HandleOf(reply_.{field}){given})"
            return cls, f"{cls}.Adopt(Runtime.HandleOf(reply_.{field}))"
        f = self.fld(resp, r["field"])
        ty = self.member_ty(f)
        prop = member(f["name"], resp)
        if f.get("render") == "required":
            return ty, f"reply_.{prop}"
        return self.opt(ty), f"reply_.{prop}"

    def fld(self, struct: str | None, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def fixed_literal(self, request: str, key: str, value) -> str:
        t = self.fld(request, key)["type"]
        if t["k"] == "boolean":
            return "true" if value else "false"
        if t["k"] == "type":
            return f"new {self.qn(t['name'])}({lit(value)})"
        if t["k"] == "string":
            return lit(value)
        if t["k"] == "integer":
            return f"{int(value)}L"
        if t["k"] == "number":
            return f"{float(value)!r}"
        raise SystemExit(f"fixed value for {request}.{key} of type {t}")

    # ------------------------------------------------------------------ wrapping functions into the internal handlers
    def handler_expr(self, signature: str, fn: str, asynchronous: bool) -> str:
        """An expression of the internal handler (ToolHandler, ...) serving the public function `fn`."""
        f = self.d["runtime"]["functions"]["kinds"][signature]
        hk = f["handler_kind"]
        h = self.d["runtime"]["handlers"]["kinds"][hk]
        cls = "global::Ish.Harness." + pascal(hk) + "Handler"
        hparams = [camel(p["name"]) + "_" for p in h["params"]]
        # The arguments the function takes, built from the handler's parameters (the callback name is dropped).
        args = []
        hp = [{**p, "name": camel(p["name"]) + "_"} for p in h["params"] if p["name"] != "name"]
        for p in f["params"]:
            t = p["type"]
            if t["k"] == "cancellation":
                args.append("cancel_")
            elif t["k"] == "json_object":
                args.append(f"Codec.ParseArguments({hp[0]['name']})")
            elif t["k"] == "chunk_sink":
                args.append("chunks_")
            elif hp and hp[0]["type"]["k"] == "map" and t["k"] == "type":
                args.append(f"Codec.Decode<{self.qn(t['name'])}>(Codec.ToElement({hp[0]['name']}))")
            elif t["k"] == "json":
                args.append(hp[0]["name"] if hp else "null")
            else:
                args.append(hp[0]["name"] if hp else "null")
        call = f"{fn}({', '.join(args)})"
        lam_params = ", ".join(hparams + ["cancel_"])
        if hk == "tool":
            lam = f"(name_, arguments_, cancel_) => "
            lam_params = "name_, arguments_, cancel_"
        else:
            lam = f"({lam_params}) => "
        returns = f["returns"]
        if asynchronous:
            if returns is None:
                body = f"async ({lam_params}) => await {call}.ConfigureAwait(false)"
            elif returns["k"] == "json":
                body = f"async ({lam_params}) => Codec.ToElement(await {call}.ConfigureAwait(false))"
            else:
                body = f"async ({lam_params}) => await {call}.ConfigureAwait(false)"
            return f"{cls}.Asynchronous({body})"
        if returns and returns["k"] == "json":
            return f"{cls}.Answering(({lam_params}) => {call})"
        body = f"({lam_params}) => {call}"
        return f"{cls}.Blocking({body})"

    # ------------------------------------------------------------------ classes
    def classes_cs(self) -> str:
        out = [BANNER, USINGS]
        for name, c in self.classes.items():
            if name in ("Agent", "Tool", "AsyncTool", "Subagent", "AsyncSubagent", "AgentStream"):
                continue
            out.append(self.class_cs(name, c))
        return pinned("".join(out))

    def check_holds(self, texts: list[str]) -> None:
        """Fails generation when an object an operation returns (the description's `result.kind == "object"`) or creates does not keep what it was given reachable:
        the receiver and every handle given to the method are in its `pins_` (kept alive until the native call returned). Nothing outlives the call: what Rust
        still uses afterwards it keeps itself (`handle.release`). A class with handle members keeps each in a property of its own."""
        text = "".join(texts)
        problems = []
        for cname, c in self.classes.items():
            region = re.search(rf"^public (?:sealed |static |partial )*class {cname}\b.*?^}}\n", text, re.M | re.S)
            if region is None:
                continue
            body = region.group(0)
            for m in c.get("methods", []):
                if m.get("internal") or m["result"]["kind"] != "object":
                    continue
                static = bool(m["static"]) or c["kind"] == "static"
                where = f"{cname}.{m['name']}"
                sig = re.search(rf"^    public (?:static )?[\w.<>?]+ {pascal(m['name'])}\(.*?^    }}\n", body, re.M | re.S)
                if sig is None:
                    problems.append(f"{where} is not emitted")
                    continue
                method = sig.group(0)
                pins = re.search(r"var pins_ = new object\?\[\] \{ (.*?) \};", method)
                if pins is None or "GC.KeepAlive(pins_)" not in method:
                    problems.append(f"{where} does not pin its receiver and arguments")
                    continue
                held = [x.strip() for x in pins.group(1).split(",")]
                _, _, items = self.signature(m)
                expected = ([] if static else ["this"]) + [v for v, q in items if q.get("handle") or q.get("kind") not in ("member", "cancellation")]
                problems += [f"{where}: {x} is not in its pins_" for x in expected if x not in held]
            for p in c["members"]:
                if p.get("handle") and c.get("constructible", True) and not c.get("internal"):
                    prop = member(p["name"], cname)
                    if not re.search(rf"^    public [\w.<>?]+ {prop} \{{ get; (?:internal )?set; \}}", body, re.M) or f"{prop} = " not in body:
                        problems.append(f"{cname} does not keep its {p['name']} handle member in a property")
        if problems:
            raise SystemExit("C#: an object does not keep what it was given reachable:\n  " + "\n  ".join(problems))

    def prop_names(self, name: str, c: dict) -> dict[str, str]:
        """member name -> the C# property name of every member (never a method's name)."""
        merged = {p["name"] for p in c.get("properties", [])} & {m["name"] for m in c.get("members", [])}
        methods = {pascal(m["name"]) for m in c.get("methods", []) + c.get("internal_methods", [])} | {pascal(p["name"]) for p in c.get("properties", []) if p["name"] not in merged}
        out = {}
        for m in c.get("members", []):
            n = member(m["name"], name)
            while n in methods or n in ("Close", "Dispose", "Handle", "Cell", "Adopt"):
                n += "_"
            out[m["name"]] = n
        return out

    def member_decl(self, name: str, m: dict, pname: str, eager: bool = False) -> str:
        host = m.get("host")
        ty = self.host_ty(host) if host else self.member_ty(m)
        if eager:
            # an eagerly built handle is configured by its constructor only: the members are read-only to callers (the SDK's own adopting code sets them)
            return doc(m["doc"], "    ") + f"    public {ty if m.get('positional') else self.opt(ty)} {pname} {{ get; internal set; }}{' = default!;' if m.get('positional') else ''}\n\n"
        if m.get("positional"):
            return doc(m["doc"], "    ") + f"    public {ty} {pname} {{ get; set; }} = default!;\n\n"
        return doc(m["doc"], "    ") + f"    public {self.opt(ty)} {pname} {{ get; set; }}\n\n"

    def merged_decl(self, name: str, c: dict, m: dict, p: dict, pname: str) -> str:
        """A member that is also a property of the creator's answer: one read-only property that reads Rust's value (the object exists once constructed)."""
        cr = c["creator"]
        pr = self.fld(cr["response"], p["field"])
        ty = self.opt(self.host_ty(m["host"]) if m.get("host") else self.member_ty(m))
        field = "_" + camel(m["name"])
        shadow = p["name"] in {x["name"] for x in c.get("shadowed_properties", [])}
        read = (f"_created?.{member(pr['name'], cr['response'])}" if shadow
                else f"_created is null ? {field} : _created.{member(pr['name'], cr['response'])}{'' if pr.get('render') == 'required' else ' ?? ' + field}")
        return (doc(m["doc"], "    ") + f"    public {ty} {pname} => {read};\n\n"
                f"    private readonly {ty} {field};\n\n")

    def ctor_cs(self, name: str, c: dict, names: dict[str, str], mods: str = "public", base: str = "", skip_host: bool = False, create: bool = False) -> str:
        """The constructor: required members positional, every other member a named optional parameter.

        With `create` the constructor runs the creator at once (`Create()`) and keeps the handle: it throws what Rust answers."""
        merged = {p["name"] for p in c.get("properties", [])}
        pos = [m for m in c.get("members", []) if m.get("positional")]
        rest = [m for m in c.get("members", []) if not m.get("positional") and m["name"] != "is_async"]
        decl, assign = [], []
        target = (lambda m: "_" + camel(m["name"]) if create and m["name"] in merged else names[m["name"]])
        for m in pos:
            ty = self.host_ty(m["host"]) if m.get("host") else self.member_ty(m)
            decl.append(f"{ty} {camel(m['name'])}")
            assign.append(f"        {target(m)} = {camel(m['name'])};\n")
        for m in rest:
            ty = self.host_ty(m["host"]) if m.get("host") else self.member_ty(m)
            decl.append(f"{self.opt(ty)} {camel(m['name'])} = null")
            assign.append(f"        {target(m)} = {camel(m['name'])};\n")
        if create:
            assign.append("        _cell = Create();\n")
        tail = " (the handle is created here and construction throws what Rust answers)" if create else " (or set it after construction)"
        return (f"    /// <summary>Builds a {name}: required members positionally, every other member by name{tail}.</summary>\n"
                f"    {mods} {name}({', '.join(decl)}){base}\n    {{\n{''.join(assign)}    }}\n\n")

    # ---- method signatures
    def signature(self, m: dict) -> tuple[list[str], list[str], list[tuple[str, dict]]]:
        """(declarations of the blocking form, call arguments forwarding them, [(variable, Param/Member)] in order)."""
        decl, fwd, items = [], [], []
        for p in m["params"]:
            if m.get("graph") and m["call"]["kind"] == "graph_run" and p.get("key") == "graph_handle":
                # the graph itself is the parameter: its handle fills the request and its nodes serve the run
                p = {**p, "name": m["graph"]["member"], "handle": {"class": m["graph"]["class"]}, "required": True, "_param": True}
            n = camel(p["name"])
            decl.append(f"{self.param_ty(p)} {n}")
            fwd.append(n)
            items.append((n, p))
        for p in m["options"]["host"]:
            n = camel(p["name"])
            decl.append(f"{self.opt(self.param_ty(p))} {n} = null")
            fwd.append(f"{n}: {n}")
            items.append((n, p))
        for mem in m["options"]["members"]:
            n = camel(mem["name"])
            ty = self.host_ty(mem["host"]) if mem.get("host") else self.member_ty(mem)
            decl.append(f"{self.opt(ty)} {n} = null")
            fwd.append(f"{n}: {n}")
            items.append((n, {"kind": "member", **mem}))
        return decl, fwd, items

    def put_items(self, body: str, m: dict, items) -> list[str]:
        """The statements setting each member parameter and option of a method in the request `body`."""
        lines = []
        for var, p in items:
            if p["kind"] != "member":
                continue
            if p.get("required") and not p.get("host") and (p.get("_param") or any(var == camel(q["name"]) for q in m["params"])):
                lines.append(self.set_param(body, p, var))
                continue
            value = self.value_expr({**p, 'required': False}, var)
            put = f"PutIn({body}, {lit(p['wire_parent'])}, " if p.get("wire_parent") else f"Put({body}, "
            lines.append(f"        Core.{put}{lit(p['key'])}, {value});\n")
        return lines

    def body_cs(self, cname: str, c: dict, m: dict, items, static: bool, names: dict[str, str]) -> str:
        """The statements filling `body`, the request of the method."""
        request = m["request"]
        call = m["call"]
        pinned = []
        if call.get("handle_field") and not static:
            pinned.append(f"        pinned_[{lit(call['handle_field'])}] = Handle();\n")
        for key, value in call.get("fixed", {}).items():
            pinned.append(f"        pinned_[{lit(key)}] = {self.fixed_literal(request, key, value)};\n")
        members = {x["name"]: x for x in c.get("members", [])}

        def puts(var: str, entries: list) -> list[str]:
            return [f"        Core.Put({var}, {lit(e['key'])}, {self.value_expr({**members[e['member']], 'required': False}, names[e['member']])});\n" for e in entries]

        pinned += [] if static else puts("pinned_", m.get("carried", []))
        lines = ["        var body_ = new Dictionary<string, object?>();\n"]
        lines += self.put_items("body_", m, items)
        # The members the class holds under an option of the call (`held`) lie beneath the call's.
        held = puts("held_", m["held"])
        if pinned or held:
            # the members the call fixes lie over the request: Rust layers them (`agent.request.layer`), as in every SDK
            base = "held_" if held else "null"
            if held:
                lines.append("        var held_ = new Dictionary<string, object?>();\n" + "".join(held))
            lines.append("        var pinned_ = new Dictionary<string, object?>();\n" + "".join(pinned) + f"        body_ = Core.Layered({base}, body_, pinned_);\n")
        return "".join(lines)

    def head_cs(self, m: dict, static_class: bool) -> tuple:
        """What the signature of a method is written from, in both its forms (an operation call and a run entry)."""
        static = m["static"] or static_class
        resp = m["response"]
        decl, fwd, items = self.signature(m)
        rt, extract = self.result_info(m, resp)
        has_cancel = any(p["kind"] == "cancellation" for p in m["options"]["host"])
        return pascal(m["name"]), static, resp, decl, fwd, items, rt, extract, has_cancel, "public static" if static else "public"

    def method_cs(self, cname: str, c: dict, m: dict, names: dict[str, str], static_class: bool) -> str:
        n, static, resp, decl, fwd, items, rt, extract, has_cancel, mod = self.head_cs(m, static_class)
        call = m["call"]
        kind = call["kind"]
        simple = kind in ("operation", "self_request")
        if simple:
            prelude = self.body_cs(cname, c, m, items, static, names)
            rs = self.resp_ty(resp)
            cancel = ", cancellation" if has_cancel else ""
            stored = next((p for p in m["params"] if p.get("stored")), None)
            if m.get("stored_functions"):
                prelude += '        body_["registered_handlers"] = _nodes.Keys.ToList();\n'
            run = f"        var reply_ = Core.Call<{rs}>({lit(call['op'])}, body_{cancel});\n"
            if stored is not None:
                # `Graph.add_node(name, function)`: the function is kept on the Graph (never sent) under the node's registered name.
                fv = next(v for v, q in items if q is stored)
                key_member = stored["stored_name_member"]
                name_v = next(v for v, q in items if q.get("key") == key_member)
                answer = self.fld(resp, "handler") if self.has_key(resp, "handler") else None
                key = f"reply_.{member(answer['name'], resp)}" if answer else (f"handler ?? {name_v}" if any(v == "handler" for v, _ in items) else name_v)
                run += f"        _nodes[{key}] = {self.handler_expr(stored['signature'], fv, False)}.AsRoute();\n"
        else:
            raise SystemExit(f"{cname}.{m['name']}: call kind {kind!r} is emitted by method_entry_cs, not here")
        ret_stmt = "" if rt is None else f"        return {extract};\n"
        sync = (doc(m["doc"], "    ") + f"    {mod} {rt or 'void'} {n}({', '.join(decl)})\n    {{\n{prelude}{run}{ret_stmt}    }}\n\n")
        # the async form
        adecl = decl + (["CancellationToken cancellationToken = default"] if has_cancel or not simple else [])
        inst = "" if static else "this."
        args = ", ".join(fwd)
        if simple and not has_cancel:
            work = f"Task.Run(() => {inst}{n}({args}))"
            aret = "Task" if rt is None else f"Task<{rt}>"
            asyn = f"    /// <summary>The async form of `{n}`.</summary>\n    {mod} {aret} {n}Async({', '.join(adecl)}) =>\n        {work};\n\n"
        elif simple:
            fwd2 = [f if not f.startswith("cancellation: ") else "cancellation: link" for f in fwd]
            aret = "Task" if rt is None else f"Task<{rt}>"
            call_expr = f"{inst}{n}({', '.join(fwd2)})"
            if rt is None:
                work = f"Core.Work(link => {{ {call_expr}; return 0; }}, cancellation, cancellationToken)"
                asyn = (f"    /// <summary>The async form of `{n}`; cancelling `cancellationToken` cancels the Rust operation as `cancellation.Cancel()` does.</summary>\n"
                        f"    {mod} async {aret} {n}Async({', '.join(adecl)}) =>\n        _ = await {work}.ConfigureAwait(false);\n\n")
            else:
                asyn = (f"    /// <summary>The async form of `{n}`; cancelling `cancellationToken` cancels the Rust operation as `cancellation.Cancel()` does.</summary>\n"
                        f"    {mod} {aret} {n}Async({', '.join(adecl)}) =>\n        Core.Work(link => {call_expr}, cancellation, cancellationToken);\n\n")
        else:
            raise SystemExit(f"{cname}.{m['name']}: call kind {kind!r} has no async form here")
        return sync + asyn

    # ---- completion-handler methods
    def handler_names(self, m: dict) -> tuple[str | None, str | None]:
        """(the entry point of a callback method, the request member that names the registered handlers)."""
        call = m["call"]
        e = self.d["entries"].get((call.get("entry") or "").removeprefix("ish_ffi_"))
        reg = ((e or {}).get("dispatch") or {}).get("registered_field")
        return e, reg

    def prepare_cs(self, cname: str, c: dict, m: dict, items, static: bool, names: dict[str, str]) -> tuple[str, str]:
        """(the text of the private method that builds the `Prepared` call, the expression that calls it)."""
        n = pascal(m["name"])
        call = m["call"]
        kind = call["kind"]
        request = m["request"]
        fdecl, fargs = [], []
        for v, p in items:
            if p["kind"] == "cancellation":
                continue
            ty = self.param_ty(p) if p["kind"] != "member" else (self.host_ty(p["host"]) if p.get("host") else self.member_ty(p))
            required = p in m["params"] or p.get("_param", False)
            fdecl.append(f"{ty} {v}" if required else f"{self.opt(ty)} {v}")
            fargs.append(v)
        body = self.body_cs(cname, c, m, [(v, p) for v, p in items if p["kind"] == "member"], static, names)
        graph_owner = camel(m["graph"]["member"]) if m["call"]["kind"] == "graph_run" else None
        if graph_owner:  # the graph's own table is the run's: its nodes were registered under the names Rust answered, nothing is copied
            lines = [body, f"        var routes_ = {graph_owner}.Nodes();\n        var names_ = routes_.Keys.ToList();\n"]
        else:
            lines = [body, "        var routes_ = new Dictionary<string, Route>();\n        var names_ = new List<string>();\n"]
        e, reg = self.handler_names(m)
        fallback = "null"
        omit_when = None
        for v, p in items:
            k = p["kind"]
            if p.get("register_omitted_when_given"):
                omit_when = v
            if k == "tools" and p.get("registers"):
                # Rust keeps the server's catalog: each tool is registered first and served under the handler name Rust answers (the object keeps the route of the registration Rust says was added).
                reg = p["registers"]
                lines.append(f"        foreach (var tool_ in {v})\n        {{\n"
                             f"            var entry_ = Core.Call<Ish.Harness.Types.McpServerRegisterResponse>({lit(reg['op'])}, new Dictionary<string, object?> {{ [\"handle\"] = Handle(), [\"kind\"] = {lit(reg['kind'])}, [\"descriptor\"] = tool_.Descriptor(), [\"has_handler\"] = tool_.Handler() is not null }});\n"
                             "            names_.Add(entry_.Handler);\n            if (entry_.Added)\n            {\n                served_[entry_.Handler] = tool_.Handler()!.AsRoute();\n            }\n            routes_[entry_.Handler] = served_[entry_.Handler];\n        }\n")
            elif k == "tools":
                lines.append(f"        foreach (var tool_ in {v})\n        {{\n            if (tool_.Function is not null)\n            {{\n                routes_[tool_.Name] = tool_.Handler()!.AsRoute();\n                names_.Add(tool_.Name);\n            }}\n        }}\n")
                if p.get("request_member"):
                    lines.append(f"        body_[{lit(p['request_member'])}] = {v}.Select(tool_ => tool_.Descriptor()).ToList();\n")
            elif k == "subagents":
                lines.append(f"        foreach (var subagent_ in {v})\n        {{\n            if (subagent_.Function is not null)\n            {{\n                routes_[subagent_.Name] = subagent_.Handler()!.AsRoute();\n                names_.Add(subagent_.Name);\n            }}\n        }}\n")
            elif k == "function":
                handler = self.handler_expr(p["signature"], v, bool(p.get("async_function")))
                eff = v
                member_fn = next((cm for cm in c.get("members", []) if cm.get("host") and cm["name"] == p["name"]), None)
                if member_fn is not None and not p.get("required"):
                    eff = f"{v} ?? {names_of(self, c, member_fn)}"
                if p.get("handler"):
                    lines.append(f"        var {v}Fn = {eff};\n        if ({v}Fn is not null)\n        {{\n            routes_[{lit(p['handler'])}] = {self.handler_expr(p['signature'], v + 'Fn', False)}.AsRoute();\n            names_.Add({lit(p['handler'])});\n        }}\n")
                elif p.get("reserved"):
                    lines.append(f"        if ({v} is not null)\n        {{\n            routes_[{lit(p['reserved'])}] = {handler}.AsRoute();\n            names_.Add({lit(p['reserved'])});\n        }}\n")
                else:
                    fallback = f"{v} is null ? null : {self.handler_expr(p['signature'], v + '!', bool(p.get('async_function')))}.AsRoute()" if not p.get("required") else f"{handler}.AsRoute()"
        if kind == "handlers":
            entry = "ish_ffi_call_with_completion_handlers"
            payload = f"Core.HandlersPayload({lit(call['op'])}, body_, names_)"
        else:
            entry = (e or {}).get("completion_entry") or call["entry"] + "_completion"
            by = ((e or {}).get("dispatch") or {}).get("by")
            if reg and self.has_key(request, reg):
                if by and self.has_key(request, by):
                    lines.append(f"        if (body_.TryGetValue({lit(by)}, out var primary_) && primary_ is not null)\n        {{\n            names_.Insert(0, primary_.ToString()!);\n        }}\n")
                if omit_when:
                    # the description's flag: with the function given, the names are not sent (Rust serves the unnamed calls with it)
                    lines.append(f"        if ({omit_when} is null)\n        {{\n            body_[{lit(reg)}] = names_;\n        }}\n")
                else:
                    lines.append(f"        body_[{lit(reg)}] = names_;\n")
            payload = "Codec.Encode(body_)"
        lines.append(f"        return new Prepared({lit(entry)}, {payload}, routes_, {fallback}, 0);\n")
        mod = "private static" if static else "private"
        text = f"    {mod} Prepared {n}Prepare({', '.join(fdecl)})\n    {{\n{''.join(lines)}    }}\n\n"
        return text, f"{n}Prepare({', '.join(fargs)})"

    def method_entry_cs(self, cname: str, c: dict, m: dict, names: dict[str, str], static_class: bool) -> str:
        n, static, resp, decl, fwd, items, rt, extract, has_cancel, mod = self.head_cs(m, static_class)
        prepare, call = self.prepare_cs(cname, c, m, items, static, names)
        rs = self.resp_ty(resp)
        cancel = "cancellation" if has_cancel else "null"
        ret = "" if rt is None else f"        return {extract};\n"
        sync = (doc(m["doc"], "    ") + f"    {mod} {rt or 'void'} {n}({', '.join(decl)})\n    {{\n"
                f"        var reply_ = Codec.Decode<{rs}>(Core.RunEntryCall({call}, {cancel}));\n{ret}    }}\n\n")
        aret = "Task" if rt is None else f"Task<{rt}>"
        asyn = (f"    /// <summary>The async form of `{n}`: async functions are served.</summary>\n"
                f"    {mod} async {aret} {n}Async({', '.join(decl + ['CancellationToken cancellationToken = default'])})\n    {{\n"
                f"        var reply_ = Codec.Decode<{rs}>(await Core.RunEntryCallAsync({call}, {cancel}, cancellationToken).ConfigureAwait(false));\n{ret}    }}\n\n")
        return sync + asyn + prepare

    def method_all(self, cname: str, c: dict, m: dict, names: dict[str, str], static_class: bool) -> str:
        if m["call"]["kind"] in ("operation", "self_request"):
            return self.method_cs(cname, c, m, names, static_class)
        return self.method_entry_cs(cname, c, m, names, static_class)

    def alternative_cs(self, name: str, c: dict, names: dict[str, str], a: dict) -> str:
        """The creator chosen by one member (`Persistence(storage=...)`): a retained session opens the storage connector."""
        when = next(m for m in c["members"] if m["name"] == a["when_member"])
        fns = [m for m in c["members"] if m.get("host") and m["host"].get("alternative") == a["when_member"]]
        storage = names[when["name"]]
        close = next((names[m["name"]] for m in fns if m["name"] != when["name"]), None)
        close_m = next((m for m in fns if m["name"] != when["name"]), None)
        storage_h = self.handler_expr(when["host"]["signature"], storage + "!", False)
        resp = a["response"]
        hf = next(f for f in self.T[resp]["fields"] if f["key"] == a.get("handle_response_field", "handle"))
        hm = member(hf["name"], resp)
        closer = ""
        if close_m is not None:
            close_h = self.handler_expr(close_m["host"]["signature"], close + "!", False)
            closer = (f"            if ({close} is not null)\n            {{\n                var closeHandler = {close_h};\n                session.OnClosed(() => Task.Run(() =>\n                {{\n                    try\n                    {{\n"
                      f"                        closeHandler.Work(new Cancellation()).GetAwaiter().GetResult();\n                    }}\n                    catch\n                    {{\n                    }}\n                }}));\n            }}\n")
        puts = self.creator_puts(c, names, a["request"]).replace("body,", "connector_,")
        return (f"        if ({storage} is not null)\n        {{\n            var connector_ = new Dictionary<string, object?>();\n{puts.replace('        Core.Put', '            Core.Put')}"
                f"            var routes = new Dictionary<string, Route> {{ [\"__ish_storage\"] = {storage_h}.AsRoute() }};\n"
                f"            var session = new Session(routes, null, {lit(a['close_notice'])});\n{closer}"
                f"            var opened = Runtime.Opened<{self.qn(resp)}>(Runtime.OpenRetained({lit(a['completion_entry'])}, Codec.Encode(connector_), session), session);\n"
                f"            return new HandleCell(Runtime.HandleOf(opened.{hm}), true, {lit(name)});\n        }}\n")

    # ---- the classes
    def class_cs(self, name: str, c: dict) -> str:
        if c["kind"] == "static":
            methods = "".join(self.method_all(name, c, m, {}, True) for m in c["methods"])
            vis = "internal" if c.get("internal") else "public"
            return doc(c["doc"]) + f"{vis} static class {name}\n{{\n{methods.rstrip(chr(10))}\n}}\n\n"
        return self.handle_class_cs(name, c)

    def creator_puts(self, c: dict, names: dict[str, str], request: str | None, skip_host: bool = True) -> str:
        out, nested = [], {}
        shadowed = {x["name"] for x in c.get("shadowed_properties", [])}

        def given(m):
            """What the request carries: the value the caller gave (the backing field of a member the creator's answer shadows)."""
            return "_" + camel(m["name"]) if m["name"] in shadowed else names[m["name"]]

        for m in c.get("members", []):
            if m.get("host") or m["name"] == "is_async":
                continue
            parent = m.get("wire_parent")
            if parent:
                nested.setdefault(parent, []).append(m)
                continue
            if not self.has_key(request, m["key"]):
                continue
            out.append(f"        Core.Put(body, {lit(m['key'])}, {self.value_expr({**m, 'required': False}, given(m))});\n")
        for parent, members in nested.items():
            var = f"{parent}_"
            for m in members:
                out.append(f"        Core.PutIn(body, {lit(parent)}, {lit(m['key'])}, {self.value_expr({**m, 'required': False}, given(m))});\n")
        return "".join(out)

    def handle_class_cs(self, name: str, c: dict) -> str:
        if c.get("shadowed_properties"):
            c = {**c, "properties": c.get("properties", []) + c["shadowed_properties"]}
        names = self.prop_names(name, c)
        cr = c.get("creator") or {"kind": "none"}
        ckind = cr["kind"]
        has_handle = c["kind"] == "handle" and ckind != "none" or c.get("handle_kind") is not None
        has_handle = ckind in ("operation", "entry", "borrowed") or c.get("handle_kind") is not None
        # a class built from a handle Rust created (not constructible): its properties are what the answer carried, kept at adoption
        adopted = c.get("constructible") is False and ckind == "operation" and bool(c.get("properties"))
        pulled = c["kind"] == "stream" and ckind == "none" and c.get("handle_kind") is not None
        closable = bool(c.get("close")) or (ckind in ("operation", "entry") and has_handle) or pulled
        vis = "internal" if c.get("internal") else "public"
        item = self.pull_item_ty(c) if pulled else None
        bases = (["IEnumerable<" + item + ">", "IAsyncEnumerable<" + item + ">"] if item else []) + (["IDisposable", "IAsyncDisposable"] if closable else [])
        ifaces = " : " + ", ".join(bases) if bases else ""
        out = [doc(c["doc"]), f"{vis} sealed class {name}{ifaces}\n{{\n"]
        if has_handle and ckind != "borrowed":
            out.append("    private readonly HandleCell _cell;\n")
            if any(p.get("registers") for m in c["methods"] for p in m["params"]):
                out.append("    private readonly System.Collections.Concurrent.ConcurrentDictionary<string, Route> served_ = new();\n")
            if adopted:
                out.extend(f"    private readonly {self.opt(self.cs(p['type']))} _{camel(p['name'])};\n" for p in c["properties"])
            elif c.get("properties"):
                out.append(f"    private {self.qn(cr['response'])}? _created;\n")
            if pulled:
                out.append("    private int _ended;\n    private readonly Pulls _pulls;\n")
            out.append("\n")
        if any(p.get("stored") for mm in c["methods"] for p in mm["params"]):
            out.append("    private readonly Dictionary<string, Route> _nodes = new();\n\n    /// <summary>The functions the host serves as the nodes of the graph, by node name.</summary>\n    internal Dictionary<string, Route> Nodes() => _nodes;\n\n")
        eager = ckind in ("operation", "entry") and c.get("constructible") is not False
        if c.get("constructible") is not False:
            out.append(self.ctor_cs(name, c, names, create=eager))
        if has_handle and ckind != "borrowed":
            if adopted:
                given = [(self.opt(self.cs(p["type"])), camel(p["name"])) for p in c["properties"]]
                out.append(f"    private {name}(HandleCell cell, {', '.join(t + ' ' + n for t, n in given)})\n    {{\n        _cell = cell;\n"
                           + "".join(f"        _{n} = {n};\n" for _, n in given) + "    }\n\n"
                           f"    /// <summary>A {name} over a handle Rust created (it releases the handle when closed), with the values its answer carried.</summary>\n"
                           f"    internal static {name} Adopt(string handle, {', '.join(t + ' ' + n for t, n in given)}) => new(new HandleCell(handle, true, {lit(name)}), {', '.join(n for _, n in given)});\n\n"
)
            else:
                pulls = f"        _pulls = new Pulls({lit(next(m for m in c['methods'] if m['name'] == 'next')['call']['op'])}, cell);\n" if pulled else ""
                out.append(f"    private {name}(HandleCell cell)\n    {{\n        _cell = cell;\n{pulls}    }}\n\n"
                           f"    /// <summary>A {name} over a handle Rust created (it releases the handle when closed).</summary>\n"
                           f"    internal static {name} Adopt(string handle) => new(new HandleCell(handle, true, {lit(name)}));\n\n"
)
        for m in c.get("members", []):
            alt_fn = bool(m.get("host")) and m["host"]["kind"] == "function" and m["host"].get("alternative")
            if m.get("host") and m["host"].get("route"):  # a named function: kept, for ish alone to call
                out.append(f"    private {self.opt(self.host_ty(m['host']))} {names[m['name']]} {{ get; }}\n\n")
                continue
            if m["name"] == "is_async" or (m.get("host") and m["host"]["kind"] not in ("tools", "subagents") and not alt_fn):
                continue
            merged = next((p for p in c.get("properties", []) if p["name"] == m["name"]), None)
            if merged is not None:
                out.append(self.merged_decl(name, c, m, merged, names[m["name"]]))
            else:
                out.append(self.member_decl(name, m, names[m["name"]], eager))
        # the handle
        if ckind == "operation":
            rs = self.qn(cr["response"])
            hf = next(f for f in self.T[cr["response"]]["fields"] if f["key"] == cr.get("handle_response_field", "handle"))
            hm = member(hf["name"], cr["response"])
            keep = f"        _created = response;\n" if c.get("properties") else ""
            if c.get("constructible") is False:
                out.append("    internal HandleCell Cell() => _cell!;\n\n    internal string Handle() => Cell().Id();\n\n")
            else:
              alt = ""
              for a in cr.get("alternatives", []):
                  alt += self.alternative_cs(name, c, names, a)
              out.append(f"    internal HandleCell Cell() => _cell;\n\n"
                       f"    private HandleCell Create()\n    {{\n{alt}        var body = new Dictionary<string, object?>();\n{self.creator_puts(c, names, cr['request'])}"
                       f"        var response = Core.Call<{rs}>({lit(cr['op'])}, body);\n{keep}"
                       f"        return new HandleCell(Runtime.HandleOf(response.{hm}), true, {lit(name)});\n    }}\n\n"
                       f"    internal string Handle() => Cell().Id();\n\n")
        elif ckind == "entry":
            out.append(self.entry_creator_cs(name, c, names))
        elif pulled:
            out.append("    internal HandleCell Cell() => _cell;\n\n")
        elif ckind == "borrowed":
            bm = next(m for m in c["members"] if m["name"] == cr["member"] or m["key"] == cr["member"] or m["key"] == cr["member"] + "_handle")
            out.append(f"    internal string Handle() => {names[bm['name']]}.Handle();\n\n")
        # properties: a no-argument accessor each, forcing creation
        for p in c.get("properties", []):
            if any(m["name"] == p["name"] for m in c.get("members", [])):
                continue
            pr = self.fld(cr["response"], p["field"])
            ty = self.opt(self.cs(p["type"]))
            pn = member(p["name"], name)
            read = f"_{camel(p['name'])}" if adopted else f"_created?.{member(pr['name'], cr['response'])}"
            out.append(f"    /// <summary>`{p['field']}` of the creator's answer, or none.</summary>\n    public {ty} {pn}()\n    {{\n        return {read};\n    }}\n\n")
        for p in c.get("close_properties", []):
            pr = self.fld(p["response"], p["field"])
            out.append(f"    /// <summary>`{p['field']}` of Rust's answer to the close; none before it, and when it holds none.</summary>\n"
                       f"    public {self.opt(self.cs(p['type']))} {member(p['name'], name)}()\n    {{\n        return _cell.CloseAnswer.HasValue ? Codec.Decode<Ish.Harness.Types.{p['response']}>(_cell.CloseAnswer.Value).{member(pr['name'], p['response'])} : null;\n    }}\n\n")
        if closable:
            out.append(self.close_cs(name, noop=ckind == "borrowed" or not has_handle))
        for m in c["methods"]:
            out.append(next_cs(item, m["doc"], "") if pulled and m["name"] == "next" else self.method_all(name, c, m, names, False))
        if pulled:
            out.append(self.pull_iteration_cs(item))
        return "".join(out).rstrip("\n") + "\n}\n\n"

    def pull_item_ty(self, c: dict) -> str:
        """The item type of a pull stream class: what its `next` method returns when it is not the end."""
        m = next(m for m in c["methods"] if m["name"] == "next")
        return self.result_info(m, m["response"])[0].rstrip("?")

    def pull_iteration_cs(self, item: str) -> str:
        """Synchronous and asynchronous iteration over `Next`, as AgentStream iterates (a stream that ended stays ended)."""
        return (f"    /// <summary>Synchronous iteration: calls `Next` until the end; leaving the loop early, or an error from a pull, closes the stream.</summary>\n    public IEnumerator<{item}> GetEnumerator()\n    {{\n"
                "        // A loop that stops before the end (a break, a return, an exception, an error from a pull) disposes the enumerator: that closes the stream (Dispose: a failure to close is not raised from the loop).\n        try\n        {\n            while (Volatile.Read(ref _ended) == 0)\n            {\n                var item = Next();\n                if (item is null)\n                {\n                    Volatile.Write(ref _ended, 1);\n                    yield break;\n                }\n                yield return item;\n            }\n        }\n        finally\n        {\n            if (Volatile.Read(ref _ended) == 0) Dispose();\n        }\n    }\n\n"
                "    System.Collections.IEnumerator System.Collections.IEnumerable.GetEnumerator() => GetEnumerator();\n\n"
                f"    /// <summary>Asynchronous iteration: calls `NextAsync` until the end; cancelling the token or leaving the loop early, or an error from a pull, closes the stream.</summary>\n    async IAsyncEnumerator<{item}> IAsyncEnumerable<{item}>.GetAsyncEnumerator(CancellationToken cancellationToken)\n    {{\n"
                "        using var linked = cancellationToken.CanBeCanceled ? cancellationToken.Register(() => Task.Run(Close)) : default;\n"
                "        try\n        {\n            while (Volatile.Read(ref _ended) == 0)\n            {\n                var item = await NextAsync().ConfigureAwait(false);\n                if (item is null)\n                {\n                    Volatile.Write(ref _ended, 1);\n                    yield break;\n                }\n                yield return item;\n            }\n        }\n        finally\n        {\n            await Runtime.DisposeLeft(Volatile.Read(ref _ended) == 0, DisposeAsync).ConfigureAwait(false);\n        }\n    }\n\n")

    def close_cs(self, name: str, noop: bool = False) -> str:
        body = "        _cell.Close();\n" if not noop else ""
        return (f"    /// <summary>Releases the handle (`handle.close`) if the object created one. Idempotent.</summary>\n    public void Close()\n    {{\n{body}    }}\n\n"
                f"    /// <summary>The async form of `Close`.</summary>\n    public Task CloseAsync() => Task.Run(Close);\n\n"
                f"    /// <summary>Releases the handle; a failure to release is swallowed (`Close` reports it).</summary>\n    public void Dispose()\n    {{\n        try\n        {{\n            Close();\n        }}\n        catch (IshException)\n        {{\n        }}\n    }}\n\n"
                f"    /// <summary>The async form of `Dispose`.</summary>\n    public ValueTask DisposeAsync() => new(Task.Run(Dispose));\n\n")

    def entry_creator_cs(self, name: str, c: dict, names: dict[str, str]) -> str:
        cr = c["creator"]
        sess = cr["session"]
        h = sess["handlers"]
        req, resp = cr["request"], cr["response"]
        hf = next(f for f in self.T[resp]["fields"] if f["key"] == "handle")
        hm = member(hf["name"], resp)
        hosts = [m for m in c["members"] if m.get("host")]
        fn = hosts[0]
        prop = names[fn["name"]]
        item = "tool" if fn["host"]["kind"] == "tools" else "subagent"
        names_ty = self.fld(req, h["names_field"])["type"]["of"]
        table = f"        foreach (var {item} in {prop})\n        {{\n            if ({item}.Function is not null)\n            {{\n                table[{item}.Name] = {item}.Handler()!;\n            }}\n        }}\n"
        if fn["host"].get("route"):  # named functions, each under its own name
            table = ""
            for m in hosts:
                sig, given = self.d["runtime"]["functions"]["kinds"][m["host"]["signature"]], names[m["name"]]
                call = f"{given}!(Codec.Decode<{self.cs(sig['params'][0]['type'])}>(arguments_))"
                run = f"Codec.ToElement({call})" if sig["returns"] else f"{{ {call}; return Codec.ToElement(null); }}"
                table += f"        Core.Serve(table, {lit(m['host']['route'])}, {given}, ToolHandler.Blocking((name_, arguments_, cancel_) => {run}));\n"
        wrap = "n" if names_ty["k"] == "string" else f"new {self.qn(names_ty['name'])}(n)"
        return (f"    internal HandleCell Cell() => _cell;\n\n"
                f"    private HandleCell Create()\n    {{\n        var body = new Dictionary<string, object?>();\n{self.creator_puts(c, names, req)}"
                f"        var table = new Dictionary<string, ToolHandler>();\n{table}"
                f"        body[{lit(h['names_field'])}] = table.Keys.Select(n => {wrap}).ToList();\n"
                f"        var session = new Session(null, ToolHandler.Table(table), {lit(cr['close_notice'])});\n"
                f"        var response = Runtime.Opened<{self.qn(resp)}>(Runtime.OpenRetained({lit(cr['completion_entry'])}, Codec.Encode(body), session), session);\n"
                f"{'        _created = response;' + chr(10) if c.get('properties') else ''}"
                f"        return new HandleCell(Runtime.HandleOf(response.{hm}), true, {lit(name)});\n    }}\n\n"
                f"    internal string Handle() => Cell().Id();\n\n")


# An iterator (`IEnumerator<T> GetEnumerator()`) is not pinned: it makes no native call of its own, and a pin would live in its state between pulls.
# The private `Advance` of a pull stream is pinned: it makes the native call of `Next` and `NextAsync`.
_PIN_SIGNATURE = re.compile(r"^    (?:public |private (?=\S+ Advance\())(?P<static>static )?(?!.*(?:\bclass\b|\boperator\b|=>|\bIEnumerator<)).*\)( : (?:base|this)\(.*\))?$")


def _object_params(signature: str) -> list[str]:
    """The names of the parameters of a method that are objects (a handle object, options, a list of them): what the call keeps reachable besides its receiver."""
    signature = re.split(r"\) : (?:base|this)\(", signature)[0].rstrip(")") + ")"
    args = signature[signature.index("(") + 1:signature.rindex(")")]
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
        words = part.split("=")[0].split()
        if len(words) >= 2 and words[0].rstrip("?") not in _PIN_SKIP and words[0] not in ("in", "ref", "out", "params", "this"):
            names.append(words[-1])
    return names


_PIN_SKIP = {"string", "int", "long", "bool", "double", "float", "short", "byte", "char", "uint", "ulong", "decimal", "CancellationToken"}


def pinned(text: str) -> str:
    """Keeps the receiver and the object parameters of every public method and constructor of the emitted classes reachable until it returns: a local holds them
    and a finally block keeps it alive (the runtime may treat an object as dead after its last use, which would let the finalizer release a handle Rust is using).
    That is the whole of it: an object a call returns remembers nothing."""
    lines = text.split("\n")
    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        m = _PIN_SIGNATURE.match(line)
        if m and i + 1 < len(lines) and lines[i + 1] == "    {":
            end = next((j for j in range(i + 2, len(lines)) if lines[j] == "    }"), None)
            if end is not None:
                held = ([] if m.group("static") else ["this"]) + _object_params(line)
                out.append(line)
                out.append("    {")
                out.append(f"        var pins_ = new object?[] {{ {', '.join(held)} }};")
                out.append("        try")
                out.append("        {")
                out.extend(("    " + b) if b else b for b in lines[i + 2:end])
                out.append("        }")
                out.append("        finally")
                out.append("        {")
                out.append("            GC.KeepAlive(pins_);")
                out.append("        }")
                out.append("    }")
                i = end + 1
                continue
        out.append(line)
        i += 1
    return "\n".join(out)


def names_of(self, c, m):
    """The C# property of a class member (by key)."""
    return member(m["name"], c["name"])


# ====================================================================================================================
# Tool, Subagent, Agent and AgentStream
# ====================================================================================================================
class AgentMixin:
    def descriptor_cs(self, name: str, c: dict, names: dict[str, str]) -> str:
        puts = "".join(f"        Core.Put(body, {lit(m['key'])}, {names[m['name']] if m.get('handle') else self.value_expr(m, names[m['name']])});\n"
                       for m in c["members"] if not m.get("host") and m["name"] != "is_async")
        return (f"    /// <summary>The descriptor Rust sees (the members that are set; the function never leaves the host).</summary>\n    internal Dictionary<string, object?> Descriptor()\n    {{\n"
                f"        var body = new Dictionary<string, object?>();\n{puts}        return body;\n    }}\n\n")

    def function_members(self, c: dict) -> tuple[list[dict], dict | None]:
        """(the positional members in order, the function member): the function is the last positional parameter."""
        fn = next((m for m in c["members"] if m.get("host") and m["host"]["kind"] == "function"), None)
        pos = [m for m in c["members"] if m.get("positional") and not m.get("host")]
        return pos, fn

    def tool_like_cs(self, name: str, c: dict, variant: dict | None) -> str:
        """Tool / Subagent and their asynchronous variants: a descriptor plus the function that runs it."""
        names = self.prop_names(name, c)
        pos, fn = self.function_members(c)
        sig = fn["host"]["signature"]
        others = [m for m in c["members"] if not m.get("positional") and not m.get("host") and m["name"] != "is_async"]
        pos_decl = ", ".join(f"{self.member_ty(m)} {camel(m['name'])}" for m in pos)
        opt_decl = ", ".join(f"{self.opt(self.member_ty(m))} {camel(m['name'])} = null" for m in others)
        sync_ty, async_ty = self.fn_delegate(sig), self.fn_delegate(sig, True)
        sets = "".join(f"        {names[m['name']]} = {camel(m['name'])};\n" for m in pos + others)
        fwd = ", ".join([camel(m["name"]) for m in pos] + ["handler", "isAsync"] + [f"{camel(m['name'])}: {camel(m['name'])}" for m in others])
        props = "".join(self.member_decl(name, m, names[m["name"]]) for m in c["members"] if not m.get("host") and m["name"] != "is_async")
        blocking = self.handler_expr(sig, "function", False)
        fwd_blocking = ", ".join([camel(m["name"]) for m in pos] + [f"function is null ? null : {blocking}", "function!", "false"] + [f"{camel(m['name'])}: {camel(m['name'])}" for m in others])
        asynchronous = self.handler_expr(sig, "function", True)
        sep = ", " if opt_decl else ""
        # a function the class may do without: nullable, and left out by default
        maybe, absent = ("", "") if fn["required"] else ("?", " = null")
        out = [doc(c["doc"]), f"public class {name}\n{{\n    private readonly ToolHandler? _handler;\n\n",
               f"    /// <summary>Builds a {name}: its required members positionally, the function that runs it, every other member by name.</summary>\n"
               f"    public {name}({pos_decl}, {sync_ty}{maybe} function{absent}{sep}{opt_decl})\n        : this({fwd_blocking})\n    {{\n    }}\n\n",
               f"    /// <summary>Builds a {name} over a handler (the asynchronous variants).</summary>\n"
               f"    internal {name}({pos_decl}, ToolHandler? handler, {sync_ty}{maybe} function, bool isAsync{sep}{opt_decl})\n    {{\n{sets}        _handler = handler;\n        Function = function;\n        IsAsync = isAsync;\n    }}\n\n",
               f"    /// <summary>The function that runs it, as it was given (an asynchronous kind returns the future of its result).</summary>\n    public {sync_ty}{maybe} Function {{ get; }}\n\n",
               f"    /// <summary>Whether the function is asynchronous (`AsyncTool`); an asynchronous function is refused by a blocking call.</summary>\n    public bool IsAsync {{ get; }}\n\n",
               props, self.descriptor_cs(name, c, names),
               "    internal ToolHandler? Handler() => _handler;\n}\n\n"]
        if variant:
            vname = variant["name"]
            vfwd = ", ".join([camel(m["name"]) for m in pos] + [f"function is null ? null : {asynchronous}", "function!", "true"] + [f"{camel(m['name'])}: {camel(m['name'])}" for m in others])
            out.append(doc(variant["doc"]) + f"public sealed class {vname} : {name}\n{{\n"
                       f"    /// <summary>Builds an {vname}: the same members as a {name}, with an asynchronous function.</summary>\n"
                       f"    public {vname}({pos_decl}, {async_ty} function{sep}{opt_decl})\n        : base({vfwd})\n    {{\n    }}\n}}\n\n")
        return "".join(out)

    # ---------------------------------------------------------------- Agent
    def agent_class_cs(self) -> str:
        c = self.classes["Agent"]
        names = self.prop_names("Agent", c)
        ra = {a["name"]: a for a in self.d["runtime"]["agent"]["members"]}
        members = c["members"]
        by_name = {m["name"]: m for m in members}
        out = [doc(c["doc"]), "public sealed class Agent\n{\n"]
        out.append(self.ctor_cs("Agent", c, names).replace("    public Agent(", "    public Agent(", 1))
        for m in members:
            ty = self.host_ty(m["host"]) if m.get("host") else self.member_ty(m)
            out.append(doc(m["doc"], "    ") + f"    public {self.opt(ty)} {names[m['name']]} {{ get; set; }}\n\n")
        # the wire members
        puts = "".join(f"        Core.Put(body, {lit(m['key'])}, {self.value_expr({**m, 'required': False}, names[m['name']])});\n" for m in members if not m.get("host"))
        out.append(f"    /// <summary>The members Rust receives (host members stay in the host).</summary>\n    internal Dictionary<string, object?> Wire()\n    {{\n        var body = new Dictionary<string, object?>();\n{puts}        return body;\n    }}\n\n")
        # the host members one layer carries (this agent's own; a run's options are another Agent value, a second layer)
        calls, helpers = [], []
        for name, a in ra.items():  # in the order of the runtime's description, as every SDK reports them
            m = by_name[name]
            prop = names[m["name"]]
            kind = a["kind"]
            local = camel(m["name"]) + "_"
            head = f"    private void Host{prop}(AgentHosts hosts)\n    {{\n"
            if kind in ("tools", "subagents"):
                var = "tool" if kind == "tools" else "subagent"
                callback = lit(a["callback"]) if kind == "subagents" else "null"
                body = (f"        var {local} = {prop};\n        if ({local} is not null)\n        {{\n"
                        f"            hosts.AddPrimitives({lit(m['name'])}, {callback}, {local}.Select({var} => new Primitive({lit(a['fact'])}, {var}.Name, {var}.Descriptor(), {var}.Handler())));\n        }}\n")
            elif kind == "functions_by_name":
                body = (f"        var {local} = {prop};\n        if ({local} is not null)\n        {{\n"
                        f"            hosts.AddHooks({lit(m['name'])}, {lit(a['callback'])}, {lit(a['fact_field'])}, {local}.ToDictionary(hook => hook.Key, hook => {self.handler_expr(a['signature'], 'hook.Value', False)}));\n        }}\n")
            else:
                asyn = bool(a.get("async_function"))
                var = camel(m['name'])
                expr = self.handler_expr(a["signature"], var, asyn)
                field = ("model_provider" if a["callback"] == "__ish_model" else "draft_model_provider") if a["callback"] in ("__ish_model", "__ish_draft_model") else None
                body = (f"        var {var} = {prop};\n        if ({var} is not null)\n        {{\n"
                        f"            hosts.AddFunction({lit(m['name'])}, {lit(a['callback'])}, {a['mask']}u, {expr}.AsRoute(), {lit(field) if field else 'null'});\n        }}\n")
            calls.append(f"        Host{prop}(hosts);\n")
            helpers.append(head + body + "    }\n\n")
        out.append(f"    /// <summary>The host members this agent carries (the one layer of a run these members make; a run's own options are another layer, and Rust chooses which serves each member).</summary>\n    internal AgentHosts Hosts()\n    {{\n        var hosts = new AgentHosts();\n{''.join(calls)}        return hosts;\n    }}\n\n" + "".join(helpers))
        out.append(self.agent_methods_cs(c, names))
        return "".join(out).rstrip("\n") + "\n}\n\n"

    def run_overrides(self, m: dict, names: dict[str, str]) -> tuple[str, str]:
        """(the `Agent` initializer holding the options that are agent members, the statements filling the per-run members)."""
        c = self.classes["Agent"]
        by_name = {mm["name"]: mm for mm in c["members"]}
        init, extra = [], []
        for p in m["options"]["host"]:
            if p["kind"] == "cancellation":
                continue
            mm = by_name.get(p["name"])
            if mm:
                init.append(f"{names[mm['name']]} = {camel(p['name'])}")
        for mem in m["options"]["members"]:
            v = camel(mem["name"])
            mm = by_name.get(mem["name"])
            if mm:
                init.append(f"{names[mm['name']]} = {v}")
            elif mem.get("host"):
                continue
            else:
                extra.append(f"        Core.Put(extra, {lit(mem['key'])}, {self.value_expr({**mem, 'required': False}, v)});\n")
        return ", ".join(init), "".join(extra)

    def agent_methods_cs(self, c: dict, names: dict[str, str]) -> str:
        out = []
        by = {m["name"]: m for m in c["methods"]}
        for key in ("run", "stream"):
            m = by[key]
            decl, fwd, items = self.signature(m)
            init, extra = self.run_overrides(m, names)
            inits = f"        var over = new Agent {{ {init} }};\n        var extra = new Dictionary<string, object?>();\n{extra}"
            stream = key == "stream"
            rt = "AgentStream" if stream else "AgentRunResponse"
            n = pascal(key)
            args = ", ".join(fwd)
            if stream:
                out.append(doc(m["doc"], "    ") + f"    public {rt} {n}({', '.join(decl)})\n    {{\n{inits}        return Open(prompt, over, extra, cancellation, false, default);\n    }}\n\n")
                out.append(f"    /// <summary>The async form of `{n}`: async functions are served.</summary>\n    public Task<{rt}> {n}Async({', '.join(decl + ['CancellationToken cancellationToken = default'])})\n    {{\n{inits}        return Task.Run(() => Open(prompt, over, extra, cancellation, true, cancellationToken));\n    }}\n\n")
            else:
                out.append(doc(m["doc"], "    ") + f"    public {rt} {n}({', '.join(decl)})\n    {{\n{inits}"
                           f"        var (composed, routes, mask) = Compose(prompt, over, extra, cancellation);\n"
                           f"        return Codec.Decode<{rt}>(Core.RunEntryCall(new Prepared(\"ish_ffi_agent_run_completion_v2\", composed, routes, null, mask), cancellation));\n    }}\n\n")
                out.append(f"    /// <summary>The async form of `{n}`: async functions are served.</summary>\n    public async Task<{rt}> {n}Async({', '.join(decl + ['CancellationToken cancellationToken = default'])})\n    {{\n{inits}"
                           f"        var (composed, routes, mask) = await Task.Run(() => Compose(prompt, over, extra, cancellation)).ConfigureAwait(false);\n"
                           f"        return Codec.Decode<{rt}>(await Core.RunEntryCallAsync(new Prepared(\"ish_ffi_agent_run_completion_v2\", composed, routes, null, mask), cancellation, cancellationToken).ConfigureAwait(false));\n    }}\n\n")
        # validate
        v = by.get("validate")
        if v:
            out.append(doc(v["doc"], "    ") + "    public void Validate()\n    {\n        Core.Call<JsonElement>(" + lit(v["call"]["op"]) + (f", new Dictionary<string, object?> {{ [{lit(v['call']['members_key'])}] = Core.Layer(Wire()) }}" if v["call"].get("members_key") else ", Wire()") + ");\n    }\n\n"
                       "    /// <summary>The async form of `Validate`.</summary>\n    public Task ValidateAsync() => Task.Run(Validate);\n\n")
        for m in c["methods"]:
            if m["call"]["kind"] == "self_request" and m["name"] != "validate":
                out.append(self.self_request_cs(m))
        out.append(self.with_host_cs(by["start_session"]["call"]))
        out.append(
            "    private (string Request, Dictionary<string, Route> Routes, uint Mask) Compose(string prompt, Agent over, Dictionary<string, object?> extra, Cancellation? cancellation)\n    {\n"
            "        var overrides = over.Wire();\n        foreach (var item in extra) overrides[item.Key] = item.Value;\n"
            "        var merged = Core.Layer(Wire(), overrides, new Dictionary<string, object?> { [\"user_prompt\"] = prompt });\n"
            "        return Core.ComposeAgent(merged, new[] { Hosts(), over.Hosts() }, cancellation);\n    }\n\n"
            "    private AgentStream Open(string prompt, Agent over, Dictionary<string, object?> extra, Cancellation? cancellation, bool allowAsync, CancellationToken cancellationToken)\n    {\n"
            "        var (composed, routes, mask) = Compose(prompt, over, extra, cancellation);\n"
            "        return OpenComposed(composed, routes, mask, cancellation, allowAsync, cancellationToken);\n    }\n\n"
            "    /// <summary>Opens the stream of an already composed request (the conformance runner composes its own).</summary>\n"
            "    internal static AgentStream OpenComposed(string composed, Dictionary<string, Route> routes, uint mask, Cancellation? cancellation, bool allowAsync, CancellationToken cancellationToken)\n    {\n"
            "        var opened = Core.Call<" + self.qn("AgentStreamOpenResponse") + ">(\"agent.stream.open\", new " + self.qn("AgentStreamOpenRequest") + "(), cancellation);\n"
            "        var id = Runtime.HandleOf(opened.Stream);\n"
            "        var stream = new HandleCell(id, true, \"the stream\");\n"
            "        TaskLink? link = null;\n"
            "        try\n        {\n"
            "            var node = JsonNode.Parse(composed)!.AsObject();\n            node[\"stream_handle\"] = id;\n"
            "            var session = new Session(routes, null);\n"
            "            // The run holds a token only when the caller gave one (a Cancellation or a cancellable host task token), as in every SDK; the stream's end releases it.\n"
            "            link = new TaskLink(cancellation, cancellationToken);\n"
            "            var done = Runtime.RunEntryAsync(\"ish_ffi_agent_run_completion_v2\", node.ToJsonString(), session, link.Cancellation, Runtime.StreamMask(mask, allowAsync));\n"
            "            return new AgentStream(stream, session, done, link);\n        }\n"
            "        catch\n        {\n"
            "            // Anything that fails after the stream was opened releases the opened handle and the task link.\n"
            "            link?.Dispose();\n"
            "            try\n            {\n                stream.Close();\n            }\n            catch\n            {\n            }\n"
            "            throw;\n        }\n    }\n")
        return "".join(out)

    def with_host_cs(self, call: dict) -> str:
        """The one way a method that starts, loads or serves sessions sends the agent: composed as for a run, with its functions opened for the call."""
        sessions = self.d["runtime"]["agent"]["sessions"]
        return (f"    /// <summary>Runs `call` with the agent in `body`: composed as for a run, without a prompt or run options, and its functions opened (`{sessions['entry']}`). Rust releases the handle when the call ends, and calls the functions until its closed notice.</summary>\n"
                "    private T WithHost<T>(Dictionary<string, object?> body, Func<T> call)\n    {\n"
                "        var (composed, routes, mask) = Core.ComposeAgent(Core.Layer(Wire()), new[] { Hosts() }, null);\n"
                f"        body[{lit(call['members_key'])}] = Codec.Parse(composed);\n"
                "        _ = Codec.Encode(body); // a request that cannot be sent is refused before anything is opened for it\n        var options = Codec.Encode(new Dictionary<string, object?> { [\"handlers\"] = mask });\n"
                f"        var session = new Session(routes, null, {lit(sessions['closed_notice'])});\n"
                f"        var opened = Runtime.Opened<HandleReply>(Runtime.OpenRetained({lit(sessions['entry'])}, options, session), session);\n"
                f"        body[{lit(call['host_key'])}] = Runtime.HandleOf(opened.Handle);\n"
                "        return call();\n    }\n\n")

    def self_request_cs(self, m: dict) -> str:
        """An agent method that sends the composed agent and the handle of its functions (`WithHost`) with its own parameters and options."""
        call, req = m["call"], m["request"]
        decl, fwd, items = self.signature(m)
        n = pascal(m["name"])
        lines = ["        var body = new Dictionary<string, object?>();\n"]
        lines += self.put_items("body", m, items)
        rt, extract = self.result_info(m, m["response"])
        sent = f"Core.Call<{self.qn(m['response'])}>({lit(call['op'])}, body)"
        if rt is None:
            lines.append(f"        WithHost(body, () => {sent});\n")
        else:
            lines.append(f"        return WithHost(body, () =>\n        {{\n            var reply_ = {sent};\n            return {extract};\n        }});\n")
        args = ", ".join(f"{v}: {v}" if not any(v == camel(q["name"]) for q in m["params"]) else v for v, _ in items)
        aret = "Task" if rt is None else f"Task<{rt}>"
        return (doc(m["doc"], "    ") + f"    public {rt or 'void'} {n}({', '.join(decl)})\n    {{\n{''.join(lines)}    }}\n\n"
                f"    /// <summary>The async form of `{n}`.</summary>\n    public {aret} {n}Async({', '.join(decl)}) =>\n        Task.Run(() => {n}({args}));\n\n")

    # ---------------------------------------------------------------- AgentStream
    def stream_cs(self) -> str:
        c = self.classes["AgentStream"]
        adv, dem, res, close = (self.d["operations"][f"agent.stream.{x}"] for x in ("advance", "demand", "result", "close"))
        ev = self.cs(self.fld(adv["response"], "event")["type"])
        dret = self.qn(dem["response"])
        demand_call = f"Core.Call<{dret}>(\"agent.stream.demand\", new Dictionary<string, object?> {{ [\"stream\"] = _stream.OpenStream(), [\"n\"] = n }})"
        result_call = f"Core.Call<{self.qn(res['response'])}>(\"agent.stream.result\", new Dictionary<string, object?> {{ [\"stream\"] = _stream.OpenStream() }}, session: _session)"
        close_call = f"Core.Call<{self.qn(close['response'])}>(\"agent.stream.close\", new Dictionary<string, object?> {{ [\"stream\"] = _stream.Id() }})"
        return doc(c["doc"]) + f'''public sealed class AgentStream : IEnumerable<StreamEvent>, IAsyncEnumerable<StreamEvent>, IDisposable, IAsyncDisposable
{{
    private readonly HandleCell _stream;
    private readonly Pulls _pulls;
    private readonly Session? _session;
    private readonly Task<string>? _done;
    private readonly TaskLink? _link;
    private int _ended;
    private int _finished;

    internal AgentStream(HandleCell stream, Session? session, Task<string>? done, TaskLink? link)
    {{
        _stream = stream;
        _pulls = new Pulls("agent.stream.advance", stream);
        _session = session;
        _done = done;
        _link = link;
    }}

    /// <summary>A stream that is dropped unread unlinks the token it owns from the caller's Cancellation, which would otherwise keep it.</summary>
    ~AgentStream() => Finish();

    /// <summary>The pull side of a stream Rust already runs (the turn of a session): there is no host task to start or release.</summary>
    internal static AgentStream Adopt(string handle) => new(new HandleCell(handle, true, "AgentStream"), null, null, null);

    /// <summary>The stream's run is over (its last event, its error, its result or its close): the host task's registration and the token the stream owns are released.</summary>
    private void Finish()
    {{
        if (Interlocked.Exchange(ref _finished, 1) != 0) return;
        _link?.Dispose();
    }}

{next_cs("StreamEvent", "Takes the next event; null at the end (`agent.stream.advance`). The first call starts the run. Cancelling the call ends only the wait.", ENDED)}    /// <summary>Adds `n` to the outstanding demand (`agent.stream.demand`).</summary>
    public {dret} Demand(long n)
    {{
        return {demand_call};
    }}

    /// <summary>The async form of `Demand`.</summary>
    public Task<{dret}> DemandAsync(long n) => Task.Run(() => Demand(n));

    /// <summary>Waits for the run and returns its response (`agent.stream.result`). Before the end of the stream it fails with Rust's `stream_not_finished` error.</summary>
    public AgentRunResponse Result()
    {{
        // Only a result that was delivered ends the stream: a failure (stream_not_finished while the run goes on) leaves the host task link in place.
        var response = Codec.Decode<AgentRunResponse>(Codec.ToElement({result_call}));
        Finish();
        return response;
    }}

    /// <summary>The async form of `Result`.</summary>
    public Task<AgentRunResponse> ResultAsync() => Task.Run(Result);

    /// <summary>Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent.</summary>
    public void Close()
    {{
        try
        {{
            if (!_stream.IsClosed) {close_call};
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

    /// <summary>Synchronous iteration: calls `Next` until the end. Leaving the loop early, or an error from a pull, closes the stream (an agent's run ends; a session's turn goes on).</summary>
    public IEnumerator<StreamEvent> GetEnumerator()
    {{
        // A loop that stops before the end (a break, a return, an exception, an error from a pull) disposes the enumerator: that closes the stream (Dispose: a failure to close is not raised from the loop).
        try
        {{
            while (Volatile.Read(ref _ended) == 0)
            {{
                var item = Next();
                if (item is null) yield break;
                yield return item;
            }}
        }}
        finally
        {{
            if (Volatile.Read(ref _ended) == 0) Dispose();
        }}
    }}

    System.Collections.IEnumerator System.Collections.IEnumerable.GetEnumerator() => GetEnumerator();

    /// <summary>Asynchronous iteration: calls `NextAsync` until the end. Leaving the loop early, or an error from a pull, closes the stream (an agent's run ends; a session's turn goes on).</summary>
    async IAsyncEnumerator<StreamEvent> IAsyncEnumerable<StreamEvent>.GetAsyncEnumerator(CancellationToken cancellationToken)
    {{
        using var linked = cancellationToken.CanBeCanceled ? cancellationToken.Register(() => Task.Run(Close)) : default;
        try
        {{
            while (Volatile.Read(ref _ended) == 0)
            {{
                var item = await NextAsync().ConfigureAwait(false);
                if (item is null) yield break;
                yield return item;
            }}
        }}
        finally
        {{
            await Runtime.DisposeLeft(Volatile.Read(ref _ended) == 0, DisposeAsync).ConfigureAwait(false);
        }}
    }}
}}

'''

    def agent_cs(self) -> str:
        out = [BANNER, USINGS]
        out.append(self.tool_like_cs("Tool", self.classes["Tool"], self.classes.get("AsyncTool")))
        out.append(self.tool_like_cs("Subagent", self.classes["Subagent"], self.classes.get("AsyncSubagent")))
        out.append(self.agent_class_cs())
        out.append(self.stream_cs())
        out.append("")
        return pinned("".join(out))
