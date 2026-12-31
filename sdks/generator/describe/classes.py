"""The classes of the SDK description (api.json `classes`): one entry per Rust noun, public or internal.

Input: sdks/c/abi/facades.json (v2: which class owns which operation, the authored decisions only) and the type model of the Rust
schemas. Everything about a call's shape is DERIVED here so no emitter decides anything per language:

* positional parameters = the request's required members in `required_order` (the class's handle member, carried members and
  fixed members excluded), then required functions / tools (rule 4);
* named options = host options first (cancellation, every optional function), then the optional request members (rules 16, 23);
* the result is a bare member when the response has one member, nothing for an acknowledgement (`ack: true`), the whole response
  otherwise (rule 5);
* a class is a value built from its creator request's members; the handle is created on first use (rule 19).

See handoff-0.2.0/contract-description.md for the full data model.
"""

from __future__ import annotations

from typing import Any

from typemodel import JSON, type_of


class ClassBuilder:
    def __init__(self, spec: dict, M, op_types: dict, entry_types: dict, schemas: dict, host: dict, runtime: dict, internal_ops: set):
        self.spec = spec
        self.kinds = spec["handle_kinds"]
        self.M = M
        self.op_types = op_types
        self.entry_types = entry_types
        self.schemas = schemas
        self.host = host
        self.runtime = runtime
        self.internal_ops = internal_ops
        self.host_members = spec["host_members"]
        self.errors: list[str] = []

    # ---- helpers ----
    def err(self, msg: str) -> None:
        self.errors.append(msg)

    def fields(self, struct: str | None) -> list[dict]:
        return self.M.types[struct]["fields"] if struct else []

    def field(self, struct: str | None, key: str) -> dict | None:
        return next((f for f in self.fields(struct) if f["key"] == key), None)

    def required_order(self, struct: str | None, call: dict | None = None) -> list[str]:
        """The positional members: Rust's operation-level `required_order` (wire names), never the schema `required` list."""
        if call is not None:
            src = self.op_types.get(call.get("op")) or self.entry_types.get(call.get("entry")) or {}
            return list(src.get("required_order", []))
        return list(self.M.types[struct].get("required_order", [])) if struct else []

    def any_of(self, call: dict) -> list[list[str]]:
        return [list(a) for a in (self.op_types.get(call.get("op")) or {}).get("any_of", [])]

    def flatten(self, members: list[dict]) -> list[dict]:
        """Rule 16/25: named options are flat. An optional request member named `options` whose type is a struct is replaced by that
        struct's members, each marked `wire_parent: "options"` (the SDK nests them under that key when it builds the request)."""
        out: list[dict] = []
        for m in members:
            t = m["type"]
            if m.get("key") == "options" and not m.get("required") and t["k"] == "type" and self.M.types.get(t["name"], {}).get("kind") == "struct":
                for f in self.fields(t["name"]):
                    out.append(self.member(f, positional=False, required=False, wire_parent=m["key"]))
            else:
                out.append(m)
        return out

    def member(self, f: dict, **extra) -> dict:
        m = {"key": f["key"], "name": f["name"], "type": f["type"], "required": f["required"], "nullable": f["nullable"],
             "doc": f["doc"], "plain": f.get("plain", False)}
        for k in ("default", "handle", "host", "const", "secret", "empty_is_a_value"):
            if k in f:
                m[k] = f[k]
        m.update(extra)
        return m

    def request_of(self, call: dict) -> tuple[str | None, str | None]:
        if call.get("entry"):
            e = self.entry_types[call["entry"]]
            return e["request"], e["response"]
        if call.get("op"):
            t = self.op_types[call["op"]]
            return t["request"], t["response"]
        return None, None

    def cancellable(self, call: dict) -> bool:
        if call.get("entry"):
            entry = self.host["entry_points"].get(call["entry"], {})
            return bool(entry.get("cancellable", False))
        return bool(call.get("op") and self.schemas[call["op"]].get("cancellable", False))

    def registered_field(self, call: dict) -> str | None:
        if call.get("entry"):
            return ((self.host["entry_points"].get(call["entry"], {}).get("dispatch")) or {}).get("registered_field")
        if call.get("kind") == "handlers":
            ops = self.host["entry_points"]["ish_ffi_call_with_handlers"]["operations"]
            return ((ops.get(call["op"], {}).get("dispatch")) or {}).get("registered_field")
        return None

    # ---- results ----
    def result_of(self, response: str | None, m: dict) -> dict:
        returns = m.get("returns")
        if m.get("result_member"):
            # the method answers one member of a multi-member response (Graph.add_node -> the node's `index`); the other members stay internal
            f = self.field(response, m["result_member"])
            if f is None:
                self.err(f"{m['name']}: result_member {m['result_member']!r} is not a response member of {response}")
            else:
                return {"kind": "bare", "field": f["key"], "name": f["name"], "type": f["type"], "nullable": f["nullable"] or not f["required"]}
        if returns:
            r = {"kind": "object", "class": returns["class"]}
            if returns.get("field"):
                f = self.field(response, returns["field"])
                if f is None:
                    self.err(f"{m['name']}: returns field {returns['field']!r} is not a response member of {response}")
                r["handle_field"] = returns["field"]
            return r
        if m.get("ack"):
            return {"kind": "ack"}
        fs = self.fields(response)
        if response and len(fs) == 1:
            f = fs[0]
            return {"kind": "bare", "field": f["key"], "name": f["name"], "type": f["type"], "nullable": f["nullable"] or not f["required"]}
        return {"kind": "whole", "type": type_of(response) if response else JSON}

    # ---- parameters ----
    def function_param(self, fn: dict, register_field: str | None) -> dict:
        p = {"kind": fn["kind"], "name": fn["name"], "required": bool(fn.get("required", False))}
        if fn.get("stored_name_member"):
            p["stored"] = True  # kept on the object (Graph), registered when the graph runs or is validated; never sent, no registered_handlers here
            register_field = None
        for k in ("signature", "handler", "reserved", "stored_name_member", "stored_under_response_member", "request_member", "registers"):
            if k in fn:
                p[k] = fn[k]
        if fn["kind"] == "tools":
            p["item"] = "Tool"
        if fn["kind"] == "subagents":
            p["item"] = "Subagent"
        if register_field:
            p["register_field"] = register_field
            if fn["name"] == "fallback" and fn["kind"] == "function":
                # A fallback handler serves every name the call's own functions do not, so Rust is told no registered names when one is given:
                # the registered_field member is OMITTED from the request then (never an empty list). Emitters read this flag, not the name.
                p["register_omitted_when_given"] = True
        return p

    def derive_method(self, cls_name: str, c: dict, m: dict, owner_kind: str | None, carried: list[str], internal: bool) -> dict:
        call = {k: m[k] for k in ("op", "entry") if m.get(k)}
        call["kind"] = m.get("call", "operation")
        stores = any(fn.get("stored_name_member") for fn in m.get("functions", []))
        if call["kind"] == "operation" and m.get("functions") and not stores:
            call["kind"] = "handlers"
        call["fixed"] = dict(m.get("fixed", {}))
        request, response = self.request_of(call)
        static = bool(m.get("static")) or c["kind"] == "static"
        hk = self.kinds.get(owner_kind) if owner_kind and not static else None
        handle_field = hk["request_field"] if hk and self.field(request, hk["request_field"]) else None
        call["handle_field"] = handle_field
        if call.get("entry"):
            ep = self.host["entry_points"].get(call["entry"], {})
            call["completion_entry"] = (ep.get("completion_form") or {}).get("entry_point") or (call["entry"] + "_completion" if ep.get("cancellable") else None)
        reg = self.registered_field(call)
        excluded = {handle_field, *carried, *call["fixed"], reg} - {None}
        if m.get("stored_functions"):
            excluded.add("registered_handlers")  # the SDK sends the names of the functions stored on the Graph
        params, host_opts, member_opts = [], [], []
        order = self.required_order(request, call)
        host_keys = set()
        for f in self.fields(request):
            if f.get("host"):
                host_keys.add(f["key"])
        omit = set(m.get("omit", [])) | set(m.get("supplied", []))  # `supplied`: the class gives the member itself (the `after` of a pull)
        form = m.get("form")
        groups0 = self.any_of(call)
        if static and not form and groups0 and all((self.field(request, k) or {}).get("handle") for k in groups0[0]):
            # Rule 4: a handle member is filled by the object that owns it. A static form has no owner, so the either-of alternative made of
            # handles (eval.run.finish: run_handle) is not available; the next alternative is positional (Evaluation.finish_run(cases, captures)).
            omit |= set(groups0[0])
            form = list(groups0[1])
        excluded |= omit
        for key in (form if form else order):
            f = self.field(request, key)
            if f is None or key in excluded or key in host_keys:
                continue
            if key in m.get("positional_skip", []):
                continue
            params.append({"kind": "member", **self.member(f)})
        function_names = set()
        for fn in m.get("functions", []):
            p = self.function_param(fn, reg)
            function_names.add(fn["name"])
            (params if p["required"] else host_opts).append(p)
        # Required functions come after the required members; keep their declared order.
        params.sort(key=lambda p: 0 if p["kind"] == "member" else 1)
        if (call["kind"] in ("handlers", "callback") and not m.get("functions")) and reg:
            self.err(f"{cls_name}.{m['name']}: dispatches through {reg} but declares no functions")
        has_cancel = any(p.get("name") == "cancellation" for p in host_opts)
        for key in sorted(host_keys, key=lambda k: [f["key"] for f in self.fields(request)].index(k)):
            f = self.field(request, key)
            if f["name"] in function_names or (f["name"] == "cancellation" and has_cancel):
                continue
            h = f["host"]
            p = {"kind": h["kind"], "name": f["name"], "required": False}
            for k in ("signature", "handler", "reserved"):
                if k in h:
                    p[k] = h[k]
            host_opts.append(p)
            has_cancel = has_cancel or f["name"] == "cancellation"
        if self.cancellable(call) and not has_cancel:
            host_opts.insert(0, {"kind": "cancellation", "name": "cancellation", "required": False})
        host_opts.sort(key=lambda p: 0 if p["kind"] == "cancellation" else 1)
        positional_keys = {p["key"] for p in params if p["kind"] == "member"}
        skip = excluded | positional_keys | host_keys
        for f in self.fields(request):
            if f["key"] in skip:
                continue
            member_opts.append(self.member(f))
        member_opts = self.flatten(member_opts)
        groups = [g for g in self.any_of(call) if not (set(g) & omit)]
        if groups:
            by_key = {f["key"]: f["name"] for f in self.fields(request)}
            for o in member_opts:
                o["either_of"] = [[by_key[k] for k in g] for g in groups if o["key"] in g]
        # A `handle` member that carries another class's object (a static class holds no handle; EvalRun.finish's persistence) is named
        # for that class's kind: Evaluation.save_run(persistence=...).
        if True:
            for o in [*member_opts, *(p for p in params if p["kind"] == "member")]:
                if o["key"] == "handle" and o.get("handle") and (static or handle_field != "handle"):
                    o["name"] = o["handle"]["kind"]
        out = {"name": m["name"], "static": static, "internal": internal,
               "any_of": [[self.field(request, k)["name"] for k in g if self.field(request, k)] for g in groups],
               "call": call, "request": request, "response": response,
               "params": params, "options": {"host": host_opts, "members": member_opts},
               "result": self.result_of(response, m), "cancellable": self.cancellable(call),
               "short_form": bool(host_opts or member_opts), "doc": self.method_doc(call, request)}
        if m.get("durable_op"):
            out["durable_op"] = m["durable_op"]
        if m.get("supplied"):
            out["supplied"] = m["supplied"]
        if m.get("requires_variant"):
            out["requires_variant"] = m["requires_variant"]
        if m.get("stored_functions"):
            out["stored_functions"] = True
        if m.get("graph_member"):
            out["graph"] = {"member": m["graph_member"], "class": m["graph_class"]}
        if m.get("entry") and call["kind"] == "connector":
            out["returns_class"] = (m.get("returns") or {}).get("class")
        return out

    def method_doc(self, call: dict, request: str | None) -> str:
        if call.get("op"):
            return self.op_types[call["op"]]["doc"]
        return ""

    # ---- classes ----
    def build(self) -> dict:
        out = {}
        for name, c in self.spec["classes"].items():
            out[name] = self.build_class(name, c)
        self.value_classes(out)
        return out

    def owner_kind(self, c: dict) -> tuple[str | None, bool]:
        """(the handle kind whose request field the class fills, whether the class owns/creates that handle)."""
        if c.get("handle_kind"):
            return c["handle_kind"], True
        uses = c.get("uses_handle")
        if uses:
            return uses["kind"], bool(uses.get("create"))
        return None, False

    def carried_members(self, c: dict, methods: list[dict]) -> list[dict]:
        out = []
        for cr in c.get("carried", []):
            key = cr["key"]
            f = None
            for m in methods:
                req, _ = self.request_of({k: m[k] for k in ("op", "entry") if m.get(k)})
                f = self.field(req, key)
                if f:
                    break
            if f is None:
                self.err(f"class carried member {key!r} is a request member of no method")
                continue
            positional = bool(cr.get("positional"))
            out.append(self.member(f, carried=True, positional=positional, required=positional or f["required"] and False))
        return out

    def build_class(self, name: str, c: dict) -> dict:
        kind = c["kind"]
        internal = bool(c["internal"])
        okind, owns = self.owner_kind(c)
        hk = self.kinds.get(okind) if okind else None
        specs = list(c["methods"]) + list(c["internal_methods"])
        carried_keys = [x["key"] for x in c.get("carried", [])]
        entry: dict[str, Any] = {"name": name, "kind": kind, "internal": internal, "constructible": c.get("constructible", kind in ("handle", "value")),
                                 "doc": c.get("doc", ""), "handle_kind": okind if (owns and kind != "static") else None,
                                 "handle_field": hk["request_field"] if hk and kind != "static" else None}
        if c.get("uses_handle") and not c["uses_handle"].get("create"):
            entry["handle_kind"] = None
        creator = None
        members: list[dict] = []
        properties, internal_properties = [], []
        carried = self.carried_members([c, ][0], specs) if c.get("carried") else []
        if kind in ("handle", "value") and okind and (owns or c.get("uses_handle")):
            if c.get("uses_handle") and not c["uses_handle"].get("create"):
                member = c["uses_handle"].get("member", c["uses_handle"]["kind"])
                hclass = self.kinds[c["uses_handle"]["kind"]]["class"]
                creator = {"kind": "borrowed", "member": member, "handle_kind": c["uses_handle"]["kind"]}
                members.append({"key": member, "name": member, "type": {"k": "string"}, "required": True, "nullable": False, "doc": f"The {hclass} whose handle the call uses.",
                                "plain": False, "positional": True, "handle": {"kind": c["uses_handle"]["kind"], "class": hclass, "list": False}})
            elif c.get("creator_entry"):
                creator, members = self.entry_creator(name, c, hk)
            elif hk["creator"]:
                cop = self.op_types[hk["creator"]]
                creator = {"kind": "operation", "op": hk["creator"], "request": cop["request"], "response": cop["response"],
                           "handle_response_field": hk.get("response_field", "handle"),
                           # Rust refuses a call that names none of an any-of group (mcp.transport.start: command or url): the class cannot be
                           # built from nothing, so no generated test constructs it without arguments.
                           "needs_input": bool(self.any_of({"op": hk["creator"]}))}
                if c.get("constructible", True):
                    members = self.creator_members(cop["request"], hk["request_field"], hk["creator"])
                if c.get("creator_alternatives"):
                    alts = []
                    for a in c["creator_alternatives"]:
                        if a.get("entry"):
                            t = self.entry_types[a["entry"]]
                            ep = self.host["entry_points"][a["entry"]]
                            alt = {"when_member": a["when_member"], "entry": a["entry"], "request": t["request"], "response": t["response"],
                                   "completion_entry": (ep.get("completion_form") or {}).get("entry_point") or a["entry"] + "_completion",
                                   "close_notice": self.runtime["connector"].get("close_notice"), "handle_kind": a["handle_kind"],
                                   "handle_field": self.kinds[a["handle_kind"]]["request_field"], "handle_response_field": "handle"}
                            known = {m["key"] for m in members if m.get("key")}
                            for fn in a["functions"]:
                                members.append({"key": None, "name": fn["name"], "type": JSON, "required": False, "nullable": False,
                                                "doc": "The host function that stores the records (a storage connector)." if fn["name"] == "storage" else "Called once when the connector's handle is released.",
                                                "plain": True, "positional": False,
                                                "host": {"kind": "function", "signature": fn["signature"], "alternative": a["when_member"]}})
                            for f in self.fields(t["request"]):
                                if f["key"] not in known:
                                    members.append(self.member(f, positional=False, required=False))
                            alts.append(alt)
                            continue
                        t = self.op_types[a["op"]]
                        alts.append({"when_member": a["when_member"], "op": a["op"], "request": t["request"], "response": t["response"],
                                     "handle_kind": a["handle_kind"], "handle_field": self.kinds[a["handle_kind"]]["request_field"]})
                        known = {m["key"] for m in members}
                        for f in self.fields(t["request"]):
                            if f["key"] not in known and f["key"] != self.kinds[a["handle_kind"]]["request_field"]:
                                members.append(self.member(f, positional=False, required=False))
                    creator["alternatives"] = alts
                for prop, field in c.get("properties", {}).items():
                    f = self.field(cop["response"], field)
                    if f is None:
                        self.err(f"{name}: property {prop!r}: {field!r} is not a creator response member")
                        continue
                    properties.append({"name": prop, "field": field, "type": f["type"], "optional": True})
                for prop, field in c.get("internal_properties", {}).items():
                    f = self.field(cop["response"], field)
                    internal_properties.append({"name": prop, "field": field, "type": f["type"] if f else JSON, "optional": True})
            else:
                creator = {"kind": "none"}
        else:
            creator = {"kind": "none"}
        if carried and creator.get("kind") == "operation" and creator.get("request"):
            # a member the class only carries into its methods is not a member of the creator's request: the creator does not send it
            for m in carried:
                if not self.field(creator["request"], m["key"]):
                    m["carried_only"] = True
        if carried:
            members = [m for m in carried if m["positional"]] + [m for m in members if m["key"] not in {x["key"] for x in carried}] + [m for m in carried if not m["positional"]]
        # positional members first, in required_order (creator request) order
        pos = [m for m in members if m.get("positional")]
        rest = [m for m in members if not m.get("positional")]
        members = pos + rest
        entry["creator"] = creator
        entry["members"] = self.flatten(members)
        entry["close"] = bool(creator and creator["kind"] in ("operation", "entry")) or bool(c.get("close"))
        if kind == "static":
            entry["close"] = False
        # A read-only property named like a member would clash (a field and a method of one name in Go, C# and Java): the member
        # already carries the value the caller set, so the property is not emitted.
        member_names = {m["name"] for m in members}
        entry["shadowed_properties"] = [dict(p) for p in properties if p["name"] in member_names]
        properties = [p for p in properties if p["name"] not in member_names]
        answered = self.answer_warnings(creator, {m["name"] for m in members} | {p["name"] for p in properties})
        entry["properties"] = properties + answered
        if c.get("close_properties"):
            closing = self.close_properties(c["close_properties"])
            if closing:
                entry["close_properties"] = closing
        entry["internal_properties"] = internal_properties
        entry["prefixes"] = list(c.get("prefixes", []))
        entry["methods"] = [self.derive_method(name, c, m, okind, carried_keys, False) for m in c["methods"] if m["name"] not in ()]
        entry["internal_methods"] = [self.derive_method(name, c, m, okind, carried_keys, True) for m in c["internal_methods"]]
        entry["excluded"] = dict(c.get("excluded", {}))
        entry["value"] = c.get("value")
        return entry

    def answer_warnings(self, creator: dict, taken: set[str]) -> list[dict]:
        """Every class whose creator answers `warnings` has a read-only property of that name; no class lists it itself."""
        f = self.field(creator.get("response"), "warnings") if creator["kind"] in ("operation", "entry") else None
        if f is None or "warnings" in taken:
            return []
        return [{"name": "warnings", "field": "warnings", "type": f["type"], "optional": True}]

    def close_properties(self, named: dict) -> list[dict]:
        """The read-only members a class fills from the answer of `handle.close` (facades.json `close_properties`: member name to
        response field). A field the close answer does not have yet gives no member."""
        response = self.op_types["handle.close"]["response"]
        found = [(name, self.field(response, field)) for name, field in named.items()]
        return [{"name": name, "field": f["key"], "type": f["type"], "response": response} for name, f in found if f is not None]

    def creator_members(self, request: str | None, handle_key: str, op: str | None = None) -> list[dict]:
        order = self.required_order(request, {"op": op})
        out = []
        for f in self.fields(request):
            if f["key"] == handle_key:
                continue
            out.append(self.member(f, positional=f["key"] in order and f["required"]))
        out.sort(key=lambda m: order.index(m["key"]) if m.get("positional") else 10_000)
        return out

    def entry_creator(self, name: str, c: dict, hk: dict) -> tuple[dict, list[dict]]:
        ce = c["creator_entry"]
        req, resp = self.entry_types[ce["entry"]]["request"], self.entry_types[ce["entry"]]["response"]
        e = self.host["entry_points"][ce["entry"]]
        sessions = self.runtime["retained_sessions"][name]
        creator = {"kind": "entry", "entry": ce["entry"], "completion_entry": (e.get("completion_form") or {}).get("entry_point"),
                   "request": req, "response": resp, "handle_response_field": "handle",
                   "close_notice": (e.get("completion_form") or {}).get("closed_notice"), "session": sessions}
        members = []
        # A class of named functions (SandboxBackend): each is served under its own name, and the request names those given under `names_member`.
        # They are named wherever they are given: functions of one shape are swapped unseen in a list of arguments.
        for fn in ce["functions"]:
            if fn["kind"] == "function":
                members.append({"key": None, "name": fn["name"], "type": JSON, "required": fn["required"], "nullable": False, "doc": fn["doc"],
                                "plain": True, "positional": False, "host": {"kind": "function", "signature": fn["signature"], "route": fn["name"]}})
                continue
            members.append({"key": fn["request_member"], "name": fn["name"], "type": {"k": "list", "of": JSON}, "required": True, "nullable": False,
                            "doc": sessions.get("doc", ""), "plain": True, "positional": True,
                            "host": {"kind": fn["kind"], "item": "Tool" if fn["kind"] == "tools" else "Subagent", "wire": fn["request_member"]}})
        if ce.get("names_member"):
            creator["names_member"] = ce["names_member"]
        replaced = {fn["request_member"] for fn in ce["functions"] if fn.get("request_member")} | {ce.get("names_member")}
        for f in self.fields(req):
            if f["key"] in replaced:
                continue
            members.append(self.member(f, positional=False))
        return creator, self.flatten(members)

    # ---- value classes (Agent, Tool, Subagent, Model) ----
    def value_classes(self, out: dict) -> None:
        raise_if = None
        for name, c in self.spec["classes"].items():
            v = c.get("value")
            if not v:
                continue
            e = out[name]
            if name == "Agent":
                e["members"] = self.agent_members(v)
                self.agent_methods(e, c)
            elif name == "Model":
                e["members"] = self.model_members(v)
                self.model_methods(e, c, v)
            elif v.get("descriptor"):
                e["members"] = self.descriptor_members(name, v)
                e["is_async"] = False
            elif v.get("variant_of"):
                base = out[v["variant_of"]]
                e["members"] = [dict(m) for m in base["members"]]
                e["is_async"] = True
                e["extends"] = v["variant_of"]
            e["creator"] = {"kind": "none"}

    def descriptor_members(self, name: str, v: dict) -> list[dict]:
        struct = v["descriptor"]
        order = v["positional"]
        members = []
        by_key = {f["key"]: f for f in self.fields(struct)}
        for key in order:
            f = by_key.get(key)
            if f is None:
                self.err(f"{name}: positional member {key!r} is not a member of {struct}")
                continue
            members.append(self.member(f, positional=True, required=True))
        # a descriptor that names an `operation` for Rust to run needs no function
        members.append({"key": None, "name": v["function"]["name"], "type": JSON, "required": "operation" not in by_key, "nullable": False,
                        "doc": "The function that runs the call." + (" It may be left out where `operation` names what Rust runs instead." if "operation" in by_key else ""),
                        "plain": False, "positional": True, "host": {"kind": "function", "signature": v["function"]["signature"]}})
        for f in self.fields(struct):
            if f["key"] in order or f["key"] in v.get("hidden", []):
                continue
            members.append(self.member(f, positional=False))
        return members

    def agent_members(self, v: dict) -> list[dict]:
        struct = v["request"]
        per_run = set(v["per_run"]) | set(v.get("hidden", []))
        spec = self.runtime["agent"]["members"]
        replaced = {w for h in spec for w in h.get("replaces", [])}
        by_name = {h["name"]: h for h in spec}
        lead = ["name", "model", "model_config", "instructions", "tools", "subagents", "subagent_definitions", "workflows"]
        # A native (Rust-run) request member whose public name the host member of the same wire-free name would take: runtime.json agent.renamed_members
        # (`subagents` -> `subagent_definitions`: the request's `subagents` array of SubagentDefinition, beside the host `subagents` of Subagent values).
        renamed = self.runtime["agent"].get("renamed_members", {})
        members: dict[str, dict] = {}
        for f in self.fields(struct):
            if f["key"] in per_run or f["key"] in replaced and f["name"] not in by_name:
                continue
            if f["key"] in renamed:
                members[renamed[f["key"]]] = dict(self.member(f, positional=False, required=False), name=renamed[f["key"]])
                continue
            if f["name"] in by_name:
                continue
            members[f["name"]] = self.member(f, positional=False, required=False)
        for h in spec:
            members[h["name"]] = {"key": h.get("wire"), "name": h["name"], "type": JSON, "required": False, "nullable": False,
                                  "doc": h.get("doc", ""), "plain": True, "positional": False,
                                  "host": {k: h[k] for k in h if k not in ("name", "doc", "replaces")}}
        ordered = [members[n] for n in lead if n in members] + [m for n, m in members.items() if n not in lead]
        return ordered

    def agent_methods(self, e: dict, c: dict) -> None:
        run_options = []
        for m in e["members"]:
            run_options.append(m)
        e["methods"] = []
        for m in c["methods"]:
            call = {"kind": m["call"], "op": m.get("op"), "entry": None, "fixed": {}, "handle_field": None}
            if m["call"] == "agent_run":
                call.update(self.runtime["agent"]["run"])
            elif m["call"] == "agent_stream":
                call.update(self.runtime["agent"]["stream"])
            elif m["name"] == "validate":
                call.update({"members_key": "options"})
            out = {"name": m["name"], "static": False, "internal": False, "call": call, "request": "AgentRunRequest" if m["name"] != "validate" else None,
                   "response": None, "params": [], "options": {"host": [], "members": []}, "result": {"kind": "ack"}, "cancellable": m["name"] != "validate",
                   "short_form": m["name"] != "validate", "doc": ""}
            if m["name"] in ("run", "stream"):
                out["params"] = [{"kind": "member", "key": "user_prompt", "name": "prompt", "type": {"k": "string"}, "nullable": False, "required": True, "doc": "The user prompt."}]
                out["options"] = {"host": [{"kind": "cancellation", "name": "cancellation", "required": False}],
                                  "members": [dict(x) for x in e["members"]] + [self.member(f) for f in self.fields("AgentRunRequest") if f["key"] in c["value"]["per_run"] and f["key"] != "user_prompt"]}
                out["result"] = {"kind": "whole", "type": type_of("AgentRunResponse")} if m["name"] == "run" else {"kind": "object", "class": "AgentStream"}
                out["response"] = "AgentRunResponse" if m["name"] == "run" else None
            elif m["name"] != "validate":
                # Such an operation takes the agent definition (`agent`) beside its own members: the positional ones are the
                # required members, the rest are options (a struct named `options` is flat, like every named option).
                r = self.op_types[m["op"]]
                rest = [f for f in self.fields(r["request"]) if f["key"] not in ("agent", self.runtime["agent"]["sessions"]["host_key"])]
                order = self.required_order(r["request"], {"op": m["op"]})
                out["call"].update({"members_key": "agent", "host_key": self.runtime["agent"]["sessions"]["host_key"]})
                out["request"] = r["request"]
                out["response"] = r["response"]
                out["params"] = [{"kind": "member", **self.member(f, positional=True, required=True)}
                                 for f in sorted((f for f in rest if f["required"]), key=lambda f: order.index(f["key"]) if f["key"] in order else 10_000)]
                out["options"] = {"host": [{"kind": "cancellation", "name": "cancellation", "required": False}] if self.cancellable(call) else [],
                                  "members": self.flatten([self.member(f, positional=False, required=False) for f in rest if not f["required"]])}
                out["cancellable"] = self.cancellable(call)
                out["short_form"] = bool(out["options"]["host"] or out["options"]["members"])
                out["result"] = self.result_of(r["response"], {**m, "name": m["name"]}) if not m.get("ack") else {"kind": "ack"}
                out["doc"] = self.method_doc(call, r["request"])
            else:
                r = self.op_types[m["op"]]
                out["response"] = r["response"]
                out["result"] = {"kind": "ack"}
            e["methods"].append(out)

    def model_members(self, v: dict) -> list[dict]:
        struct = v["request"]
        members = []
        order = set(v["positional"])
        for f in self.fields(struct):
            if f["key"] == v["prompt_key"] or f["key"] == "messages" and False:
                continue
            members.append(self.member(f, positional=f["key"] in order, required=f["key"] in order))
        members.sort(key=lambda m: 0 if m.get("positional") else 1)
        return members

    def model_methods(self, e: dict, c: dict, v: dict) -> None:
        r = self.op_types["model.generate"]
        opts = [self.member(f) for f in self.fields(v["request"]) if f["key"] not in (v["prompt_key"],) and f["key"] not in v["positional"]]
        prompt = self.field(v["request"], v["prompt_key"])
        params = [{"kind": "member", **self.member(prompt)}] if prompt else [{"kind": "member", "key": "prompt", "name": "prompt", "type": {"k": "string"}, "nullable": False,
                                                                                 "required": True, "doc": "The prompt."}]
        e["methods"] = [{"name": "generate", "static": False, "internal": False,
                         "call": {"kind": "self_request", "op": "model.generate", "entry": None, "fixed": {}, "handle_field": None, "prompt_key": v["prompt_key"]},
                         "request": r["request"], "response": r["response"], "params": params,
                         "options": {"host": [{"kind": "cancellation", "name": "cancellation", "required": False}], "members": opts},
                         "result": self.result_of(r["response"], {"name": "generate"}), "cancellable": True, "short_form": True, "doc": r["doc"]}]
