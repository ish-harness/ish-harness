"""Java emission of the classes (api.json `classes`): the public handle, value and static classes and the typed operation layer.

Every class is built from its members (rule 19); a handle class makes its handle in its constructor (eager). The bespoke calls
(Agent, the retained entry points, the graph run, the connector) are in java_calls.py.
"""

from __future__ import annotations

import json

from java_calls import CallsMixin
from java_util import ALL_IMPORTS, FUNCTIONS, constructors, getter, head, ident, javadoc, lit, method_ident

def java_literal(value) -> str:
    """A constant of the description (a string, boolean or number) as a Java expression."""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return json.dumps(value) + ("L" if isinstance(value, int) else "")
    return lit(value)


class ClassesMixin(CallsMixin):
    # ---- host members and parameters ----
    def host_ty(self, host: dict, name: str = "") -> str:
        """The Java type of a host-side member (never sent): functions, tool lists, the cancellation."""
        kind = host["kind"]
        if kind == "tools":
            ty = "List<Tool>"
        elif kind == "subagents":
            ty = "List<Subagent>"
        elif kind == "cancellation":
            ty = "Cancellation"
        elif kind == "functions_by_name":
            ty = f"Map<String, {FUNCTIONS[host['signature']][0]}>"
        elif kind in ("function", "callback"):
            sig = host.get("signature")
            if sig not in FUNCTIONS:
                raise SystemExit(f"host member {name}: unknown function signature {sig!r}")
            blocking, asynchronous = FUNCTIONS[sig]
            ty = asynchronous if name.startswith("async_") and asynchronous else blocking
        else:
            raise SystemExit(f"host member {name}: unknown host kind {kind!r}")
        return f"Map<String, {ty}>" if host.get("map") else ty

    def param_ty(self, p: dict) -> str:
        k = p["kind"]
        if k == "member":
            return self.member_ty(p)
        if k == "graph":
            return p["class"]
        return self.host_ty(p, p["name"])

    # ---- classes ----
    def class_files(self) -> dict[str, str]:
        out = {}
        for name, c in self.classes.items():
            if c["internal"]:
                continue
            pkg = self.package_of(name)
            out[(f"{pkg}/" if pkg else "") + f"{name}.java"] = self.class_java(c)
            if self.options_name(c):
                out[(f"{pkg}/" if pkg else "") + f"{self.options_name(c)}.java"] = self.options_java(c)
        out["Operations.java"] = self.operations_java()
        out["Agents.java"] = self.agents_java()
        out.update(self.routes_files())
        return out

    def member_comps(self, c: dict) -> list[tuple[str, str, str, str]]:
        return [(self.member_ty(m), ident(m["name"]), m.get("doc", ""), "null") for m in c.get("members", [])]

    def creator_kind(self, c: dict) -> str:
        return (c.get("creator") or {}).get("kind", "none")

    def eager(self, c: dict) -> bool:
        """Whether a caller constructs the class and Rust makes its handle in the constructor (kind handle, constructible, an operation or entry creator)."""
        return c["kind"] == "handle" and c.get("constructible", True) and not c.get("extends") and self.creator_kind(c) in ("operation", "entry")

    def options_name(self, c: dict) -> str | None:
        """The name of the options class of an eager handle: `<Type>Options`, `<Type>OptionsInit` when that is a schema type; None without optional members."""
        if not self.eager(c) or not [m for m in c.get("members", []) if not m.get("positional")]:
            return None
        name = c["name"] + "Options"
        return name + "Init" if name in self.T else name

    def options_java(self, c: dict) -> str:
        n = self.options_name(c)
        opt = [m for m in c.get("members", []) if not m.get("positional")]
        comps = [(self.member_ty(m), ident(m["name"]), m.get("doc", ""), "null") for m in opt]
        enums = frozenset(k for k, v in self.T.items() if v["kind"] == "enum")
        return (head(self.package_of(c["name"])) + ALL_IMPORTS + javadoc(f"The optional members of {c['name']}, passed to its constructor (an empty {n} keeps every default).")
                + f"public final class {n} {{\n" + constructors(n, comps, [], value_semantics=False, enums=enums) + "}\n")

    def class_java(self, c: dict) -> str:
        if c.get("extends"):
            return self.subclass_java(c)
        if c["kind"] == "stream":
            return self.stream_java() if c["name"] == "AgentStream" else self.pull_stream_java(c)
        n, kind = c["name"], c["kind"]
        creator = c.get("creator") or {"kind": "none"}
        owns = creator["kind"] in ("operation", "entry")
        has_handle = owns or creator["kind"] == "borrowed"
        positional = [ident(m["name"]) for m in c.get("members", []) if m.get("positional")]
        comps = self.member_comps(c)
        modifiers = "public final class" if kind != "value" or not self.extended(n) else "public class"
        implements = []
        if c.get("close") and (creator["kind"] in ("operation", "entry", "borrowed")):
            implements.append("AutoCloseable")
        if has_handle:
            implements.append("HandleOwner")
        body = []
        if kind == "static":
            body.append(f"  private {n}() {{}}\n\n")
        elif not c.get("constructible", True):
            body.append("")
        else:
            answered = {ident(m["name"]): f"Wire.get(data, {lit(s['field'])}, {self.dec(m['type'])})"
                        for s in c.get("shadowed_properties", []) for m in c["members"] if m["name"] == s["name"]}
            eager = self.eager(c)
            body.append(constructors(n, comps, positional, value_semantics=kind == "value" and not has_handle, enums=frozenset(k for k, v in self.T.items() if v["kind"] == "enum"), answered=answered,
                                     handle_tail="    this.cell = HandleCell.of(create(), " + lit(n) + ");\n" if eager else None, options_type=self.options_name(c), secret=frozenset(ident(m["name"]) for m in c["members"] if m.get("secret")),
                                     # The function `close` of a sandbox is told of an end; `close()` of the class releases the handle. One name, one meaning.
                                     unread=frozenset({"close"} if has_handle and c.get("close") else ())) + "\n")
        body.append(self.class_extras(c))
        if kind != "static":
            body.append(self.wire_method(c))
        if has_handle:
            body.append(self.handle_machinery(c, creator, owns))
        elif c.get("close"):
            body.append("  /** Releases the handle if the object created one; this class has none, so it releases nothing. Idempotent. */\n  public void close() {\n  }\n\n"
                        "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return CompletableFuture.completedFuture(null);\n  }\n\n")
        for p in c.get("properties", []):
            body.append(self.property_java(p))
        for p in c.get("close_properties", []):
            body.append(self.close_property_java(p))
        for m in c.get("methods", []):
            body.append(self.method_java(c, m))
        return (head(self.package_of(n)) + ALL_IMPORTS + javadoc(c["doc"] or f"The {n} class.")
                + f"{modifiers} {n}{' implements ' + ', '.join(implements) if implements else ''} {{\n" + "".join(body).rstrip() + "\n}\n")

    def extended(self, name: str) -> bool:
        """Whether another class extends this one (so it is not final)."""
        return any(c.get("extends") == name for c in self.classes.values())

    def wire_method(self, c: dict) -> str:
        puts = []
        for m in c.get("members", []):
            if m.get("host"):
                continue
            if m.get("wire_parent"):
                puts.append(f"    Wire.putIn(object, {lit(m['wire_parent'])}, {lit(m['key'])}, {ident(m['name'])}, {self.member_enc(m)});\n")
            else:
                puts.append(f"    Wire.{'putSent' if m.get('null_sent') else 'put'}(object, {lit(m['key'])}, {ident(m['name'])}, {self.member_enc(m)});\n")
        return ("  /** The members as the wire carries them (host functions are never sent). */\n  ObjectNode wire() {\n    ObjectNode object = Wire.object();\n" + "".join(puts)
                + "    return object;\n  }\n\n")

    # ---- the handle ----
    def handle_machinery(self, c: dict, creator: dict, owns: bool) -> str:
        n = c["name"]
        if creator["kind"] == "borrowed":
            member = ident(creator["member"])
            return (f"  /** The handle this class works on: the handle of its `{creator['member']}` member. */\n  @Override\n  public String handleId() {{\n    return {member}.handleId();\n  }}\n\n")
        close = ""
        if c.get("close"):
            close = ("  /** Releases the handle if Rust made it. Idempotent; later calls fail with Rust's `handle_closed` error. */\n  @Override\n  public void close() {\n    cell.close();\n  }\n\n"
                     "  /** The async counterpart of `close`. */\n  public CompletableFuture<Void> closeAsync() {\n    return Ish.async(() -> {\n      close();\n      return null;\n    });\n  }\n\n")
        handle_id = ("  /** The handle id: Rust made the handle from the members of this class when it was constructed. */\n  @Override\n  public String handleId() {\n    return cell.id();\n  }\n\n")
        if not c.get("constructible", True):
            return (f"  private final HandleCell cell;\n  private volatile JsonNode created;\n\n"
                    f"  private {n}(String handle) {{\n    this.cell = HandleCell.of(handle, {lit(n)});\n  }}\n\n  private {n}(HandleCell attached) {{\n    this.cell = attached;\n  }}\n\n"
                    f"  /** The class over a handle Rust already made (the answer of the call that returns it). */\n  static {n} attach(String handle) {{\n    return new {n}(handle);\n  }}\n\n"
                    + (f"  /** The class over a handle Rust already made, with the answer that made it (its properties read it). */\n  static {n} attach(String handle, JsonNode answer) {{\n    {n} made = new {n}(handle);\n    made.created = answer;\n    return made;\n  }}\n\n" if c.get("properties") else "") +
                    f"  /** The class over a handle another object owns: it never releases it (a request decoded from JSON). */\n  static {n} borrow(String handle) {{\n    return new {n}(HandleCell.borrowed(handle, {lit(n)}));\n  }}\n\n"
                    + handle_id + close)
        served = "  private final Map<String, Session.Route> served = new java.util.concurrent.ConcurrentHashMap<>();\n" if any(p.get("registers") for m in c["methods"] for p in m["params"]) else ""
        return (f"  private final HandleCell cell;\n  private volatile JsonNode created;\n{served}\n"
                f"  private {n}(HandleCell attached) {{\n    this.cell = attached;\n  }}\n\n"
                f"  /** The class over a handle Rust already made (the answer of the call that returns it). */\n  static {n} attach(String handle) {{\n    return new {n}(HandleCell.of(handle, {lit(n)}));\n  }}\n\n"
                f"  /** The class over a handle another object owns: it never releases it (a request decoded from JSON). */\n  static {n} borrow(String handle) {{\n    return new {n}(HandleCell.borrowed(handle, {lit(n)}));\n  }}\n\n"
                + self.create_method(c, creator) + handle_id + close)

    def create_method(self, c: dict, creator: dict) -> str:
        if not c.get("constructible", True):
            return ""
        if creator["kind"] == "entry":
            return self.create_entry(c, creator)
        alts = creator.get("alternatives", [])
        lines = ["    ObjectNode body = wire();\n"]
        lines += [f"    body.remove({lit(m['key'])});\n" for m in c.get("members", []) if m.get("carried_only")]
        lines.append(f"    String operation = {lit(creator['op'])};\n")
        entry_alts = []
        for alt in alts:
            member = ident(alt["when_member"])
            if alt.get("entry"):
                entry_alts.append(alt)
                continue
            lines.append(f"    if ({member} != null) {{\n      operation = {lit(alt['op'])};\n    }}\n")
        for alt in entry_alts:
            member = ident(alt["when_member"])
            close = next((m for m in c["members"] if m["name"] == "storage_close"), None)
            lines.append(f"    if ({member} != null) {{\n      Map<String, Session.Route> routes = new HashMap<>();\n      routes.put(\"__ish_storage\", Routes.storage({member}));\n"
                         f"      Session session = new Session(routes, null, true, List.of({lit(alt['close_notice'])}));\n"
                         + (f"      if ({ident(close['name'])} != null) {{\n        session.onClosed({ident(close['name'])});\n      }}\n" if close else "")
                         + f"      JsonNode opened = Calls.open({lit(alt['completion_entry'])}, body, session);\n      created = opened;\n"
                         f"      return Wire.handleOf(Wire.get(opened, {lit(alt['handle_response_field'])}, Wire::asString));\n    }}\n")
        lines.append("    JsonNode data = Ish.call(operation, body);\n    created = data;\n")
        lines.append("    return Wire.handleOf(Wire.get(data, \"handle\", Wire::asString));\n")
        return "  private String create() {\n" + "".join(lines) + "  }\n\n"

    def property_java(self, p: dict) -> str:
        ty = self.jty(p["type"])
        return (javadoc(f"The `{p['field']}` of the answer Rust gave when it made the handle (null when this class did not make it).", "  ")
                + f"  public {ty} {ident(p['name'])}() {{\n    cell.id();\n    JsonNode data = created;\n"
                f"    return data == null ? null : Wire.get(data, {lit(p['field'])}, {self.dec(p['type'])});\n  }}\n\n")

    def close_property_java(self, p: dict) -> str:
        return (javadoc(f"The `{p['field']}` of Rust's answer to the close; null before it, and when it holds none.", "  ")
                + f"  public {self.jty(p['type'])} {ident(p['name'])}() {{\n    JsonNode data = cell.closeAnswer();\n"
                f"    return data == null ? null : Wire.get(data, {lit(p['field'])}, {self.dec(p['type'])});\n  }}\n\n")

    # ---- methods ----
    def method_java(self, c: dict, m: dict) -> str:
        kind = m["call"]["kind"]
        if c["name"] == "Agent" and (kind in ("agent_run", "agent_stream") or (kind == "self_request" and not m["request"])):
            return self.agent_methods(c, m)
        if kind in ("operation", "handlers", "callback", "graph_run", "self_request"):
            return self.call_method(c, m)
        return self.bespoke_method(c, m)

    def ret_type(self, m: dict) -> tuple[str, str, str]:
        """(Java return type, expression turning `data` into it, the boxed type of the async form)."""
        r = m["result"]
        k = r["kind"]
        if k == "ack":
            return "void", "", "Void"
        if k == "bare":
            ty = self.jty(r["type"])
            return ty, f"Wire.get(data, {lit(r['field'])}, {self.dec(r['type'])})", ty
        if k == "whole":
            t = r["type"]
            if t["k"] == "json":
                return "Object", "Wire.toPlain(data)", "Object"
            return t["name"], self.dec_call(t, "data"), t["name"]
        if k == "object":
            cls = r["class"]
            made = f"Wire.get(data, {lit(r.get('handle_field') or 'handle')}, Wire::asString)"
            c = self.classes[cls]
            attached = f"{cls}.attach({made}, data)" if c.get("properties") and not c.get("constructible", True) else f"{cls}.attach({made})"
            return cls, attached, cls
        raise SystemExit(f"unknown result {r}")

    def request_body(self, c: dict, m: dict, has_options: bool) -> list[str]:
        """The statements that make `body`, the request object: the options, the positional members, the constants, the instance's handle and its carried members."""
        call, req = m["call"], m["request"]
        lines = []
        if call["kind"] == "self_request" and call.get("members_key"):
            # the composed agent goes under its own key; the options value carries the rest of the request
            lines.append(f"    ObjectNode body = {'Wire.bodyOf(options, given -> ' + self.encode_call({'k': 'type', 'name': req}, 'given') + ')' if has_options else 'Wire.object()'};\n"
                         f"    Agents.Composed composed = composeOwn();\n    body.set({lit(call['members_key'])}, composed.request());\n")
        elif call["kind"] == "self_request":
            given = f"options == null ? null : Wire.body({self.encode_call({'k': 'type', 'name': req}, 'options')})" if has_options else "null"
            lines.append(f"    ObjectNode body = Wire.body(Ish.layer(wire(), {given}));\n")
        elif req and has_options:
            lines.append(f"    ObjectNode body = Wire.bodyOf(options, given -> {self.encode_call({'k': 'type', 'name': req}, 'given')});\n")
        else:
            lines.append("    ObjectNode body = Wire.object();\n")
        for p in m["params"]:
            if p["kind"] == "member":
                lines.append(f"    Wire.{'putSent' if p.get('null_sent') else 'put'}(body, {lit(p['key'])}, {ident(p['name'])}, {self.member_enc(p)});\n")
            elif p["kind"] == "graph":
                lines.append(f"    body.put(\"graph_handle\", {ident(p['name'])}.handleId());\n")
        pinned = []
        for key, value in call.get("fixed", {}).items():
            pinned.append(f"    pinned.set({lit(key)}, Wire.fromPlain({java_literal(value)}));\n")
        if call.get("handle_field") and not m["static"]:
            pinned.append(f"    pinned.put({lit(call['handle_field'])}, handleId());\n")
        if not m["static"]:
            # the class holds these request members (api.json `carried`): its value is sent as it is, no per-call value layers over it
            for carried in m.get("carried", []):
                mem = next(x for x in c["members"] if x["name"] == carried["member"])
                pinned.append(f"    Wire.put(pinned, {lit(carried['key'])}, {ident(mem['name'])}, {self.member_enc(mem)});\n")
        if pinned:
            # the members the call fixes lie over the request: Rust layers them (`agent.request.layer`), as in every SDK
            lines.append("    ObjectNode pinned = Wire.object();\n" + "".join(pinned) + "    body = Wire.body(Ish.layer(null, body, pinned));\n")
        return lines

    def holds_nodes(self, p: dict) -> bool:
        """Whether a member is a handle class that stores host node functions (a Graph)."""
        h = p.get("handle")
        return bool(h) and not h["list"] and any((q.get("stored") or q.get("stored_as")) for x in self.classes[h["class"]].get("methods", []) for q in x["params"])

    def function_params(self, m: dict) -> list[tuple[dict, str]]:
        """The function-like parameters of a method (positional or option) with the Java expression that reads each."""
        out = [({**p, "kind": "graph"} if p["kind"] == "member" and self.holds_nodes(p) else p, ident(p["name"])) for p in m["params"]
               if (p["kind"] != "member" or self.holds_nodes(p)) and not (p.get("stored") or p.get("stored_as"))]
        out += [(p, ident(p["name"])) for p in m["options"]["host"] if p["kind"] in ("function", "tools", "subagents")]
        return out

    def route_lines(self, m: dict, entry_kind: str) -> tuple[list[str], str]:
        """The statements that fill `routes` and `names` from the function parameters, and the Java expression of the fallback route (or null)."""
        lines, fallback = [], "null"
        for p, var in self.function_params(m):
            k = p["kind"]
            if k == "graph":
                continue
            elif k == "function":
                route = f"Routes.function({var})"
                fixed = p.get("handler") or p.get("reserved")
                if fixed:
                    lines.append(f"    if ({var} != null) {{\n      routes.put({lit(fixed)}, {route});\n      names.add({lit(fixed)});\n    }}\n")
                else:
                    fallback = f"{var} == null ? null : {route}"
                    dispatch = next((q for q in m["params"] if q.get("kind") == "member" and q["name"] in ("tool_name", "step_name")), None)
                    if p.get("register_field") and dispatch:
                        lines.append(f"    if ({var} != null) {{\n      names.add({ident(dispatch['name'])});\n    }}\n")
            elif k == "tools" and p.get("registers"):
                # Rust keeps the server's catalog: each tool is registered first and served under the handler name Rust answers (the object keeps the route of the registration Rust says was added).
                reg = p["registers"]
                lines.append(f"    if ({var} != null) {{\n      for (Tool item : {var}) {{\n        ObjectNode entry = Wire.object();\n        entry.put(\"handle\", handleId());\n"
                             f"        entry.put(\"kind\", {lit(reg['kind'])});\n        entry.set(\"descriptor\", (JsonNode) item.wire());\n        entry.put(\"has_handler\", true);\n"
                             f"        JsonNode answer = Ish.call({lit(reg['op'])}, entry);\n        String handler = Wire.get(answer, \"handler\", Wire::asString);\n"
                             "        names.add(handler);\n        if (Wire.get(answer, \"added\", Wire::asBool)) {\n          served.put(handler, Routes.tool(item));\n        }\n        routes.put(handler, served.get(handler));\n      }\n    }\n")
            else:
                item = "Tool" if k == "tools" else "Subagent"
                route = "Routes.tool(item)" if k == "tools" else "Routes.subagent(item)"
                lines.append(f"    if ({var} != null) {{\n      for ({item} item : {var}) {{\n        routes.put(item.getName(), {route});\n        names.add(item.getName());\n      }}\n    }}\n")
                if p.get("request_member"):
                    lines.append(f"    if ({var} != null) {{\n      body.set({lit(p['request_member'])}, Wire.listOf(({item} item) -> (JsonNode) item.wire()).apply({var}));\n    }}\n")
        return lines, fallback

    @staticmethod
    def prepare(m: dict) -> dict:
        """The method with its graph handle (a plain string in the description) replaced by the Graph the host passes."""
        g = m.get("graph")
        if not g:
            return m
        params = [({"kind": "graph", "name": g["member"], "class": g["class"], "required": True} if p.get("name") == "graph_handle" else p) for p in m["params"]]
        return {**m, "params": params}

    def call_method(self, c: dict, m: dict) -> str:
        m = self.prepare(m)
        name = method_ident(m["name"])
        call = m["call"]
        kind = call["kind"]
        params = m["params"]
        stored = [p for p in params if (p.get("stored") or p.get("stored_as"))]
        host = m["options"]["host"]
        has_options = bool(host or m["options"]["members"])
        serves = kind in ("handlers", "callback", "graph_run") and not stored
        rt, extract, boxed = self.ret_type(m)
        static = "static " if m["static"] else ""
        sig = ", ".join(f"{self.param_ty(p)} {ident(p['name'])}" for p in params)
        args = ", ".join(ident(p["name"]) for p in params)
        req_ty = m["request"]
        cancellable = any(p["kind"] == "cancellation" for p in host) or serves
        lines = []
        # the host options read from `options`
        for p in host:
            if p["kind"] != "cancellation":
                lines.append(f"    {self.param_ty(p)} {ident(p['name'])} = Wire.from(options, {req_ty}::{getter(ident(p['name']))});\n")
        lines += self.request_body(c, m, has_options)
        if serves:
            route_lines, fallback = self.route_lines(m, kind)
            owner = next((var for p, var in self.function_params(m) if p["kind"] == "graph"), None)
            if owner:  # the graph's own table is the run's: the nodes were registered under the names Rust answered, nothing is copied
                lines.append(f"    Map<String, Session.Route> routes = {owner}.nodes();\n    List<String> names = List.copyOf(routes.keySet());\n")
            else:
                lines.append("    Map<String, Session.Route> routes = new HashMap<>();\n    List<String> names = new ArrayList<>();\n")
            lines += route_lines
            lines += self.serve_lines(c, m, fallback)
            call_expr = "run"
        else:
            cancel_arg = ", cancel" if cancellable else ""
            if m.get("stored_functions"):
                lines.append("    body.set(\"registered_handlers\", Wire.listOf(Wire::str).apply(new ArrayList<>(nodes.keySet())));\n")
            lines.append(f"    JsonNode data = Ish.call(operation, body{cancel_arg});\n")
            for p in stored:
                node = f"Wire.get(data, {lit(p['stored_under_response_member'])}, Wire::asString)"  # Rust names the handler it will call
                lines.append(f"    nodes.put({node}, Routes.function({ident(p['name'])}));\n")
        if rt == "void":
            pass
        else:
            lines.append(f"    return {extract};\n")
        if rt == "void" and not serves:
            lines[-1] = lines[-1].replace("    JsonNode data = ", "    ")
        if call.get("host_key"):
            # the agent's functions are open for the call only; the sessions and servers it made keep their own share in Rust
            start = next(i for i, line in enumerate(lines) if "Ish.call(operation, body" in line)
            opened = ["    try (HandleCell host = openHost(composed)) {\n", f"      body.put({lit(call['host_key'])}, host.id());\n"]
            sent = [f"  {line}" for line in lines[start:]]
            if rt == "void" or m["result"]["kind"] == "whole":
                lines[start:] = [*opened, *sent, "    }\n"]
            else:
                # the object is made before the handle is closed: when only the close fails, it is closed too
                sent[-1] = sent[-1].replace("return ", "made = ", 1)
                lines[start:] = [f"    {rt} made = null;\n", *opened, *sent, "    } catch (RuntimeException | Error error) {\n      Calls.discard(made);\n      throw error;\n    }\n    return made;\n"]
        self.performs = getattr(self, "performs", 0) + 1
        impl = f"perform{self.performs}"
        op_arg = lit(call["op"]) if call.get("op") else "null"
        impl_params = ["String operation"] + ([sig] if sig else []) + ([f"{req_ty} options"] if has_options else []) + (["Cancellation cancel"] if cancellable else []) + (["boolean allowAsync"] if serves else [])
        doc = javadoc(m["doc"], "  ")
        cancel_of = "options == null ? null : options.getCancellation()" if any(p["kind"] == "cancellation" for p in host) else "null"
        out = [f"  private {static}{rt} {impl}({', '.join(impl_params)}) {{\n{''.join(lines)}  }}\n\n"]
        pos = [args] if args else []

        def impl_args(options: str, cancel: str, allow: str) -> str:
            return ", ".join([op_arg] + pos + ([options] if has_options else []) + ([cancel] if cancellable else []) + ([allow] if serves else []))

        forms = [(sig, impl_args("null", "null", "false"), impl_args("null", "c", "true"), "null")]
        if has_options:
            forms.append((", ".join(pos_sig for pos_sig in ([sig] if sig else []) + [f"{req_ty} options"]),
                          impl_args("options", cancel_of, "false"), impl_args("options", "c", "true"), cancel_of))
        for form_sig, sync_args, async_args, cancel in forms:
            out.append(doc + f"  public {static}{rt} {name}({form_sig}) {{\n    {'' if rt == 'void' else 'return '}{impl}({sync_args});\n  }}\n\n")
        future = f"CompletableFuture<{boxed}>"
        for form_sig, sync_args, async_args, cancel in forms:
            if cancellable:
                body = f"    Cancellation cancel = {cancel};\n    return Ish.async(cancel, c -> {self.async_run(f'{impl}({async_args})', rt)});\n"
            else:
                body = f"    return Ish.async(() -> {self.async_run(f'{impl}({sync_args})', rt)});\n"
            out.append(f"  /** The async counterpart of `{m['name']}`. */\n  public {static}{future} {name}Async({form_sig}) {{\n{body}  }}\n\n")
        return "".join(out)

    @staticmethod
    def async_run(call: str, rt: str) -> str:
        return f"{{\n      {call};\n      return null;\n    }}" if rt == "void" else call

    def serve_lines(self, c: dict, m: dict, fallback: str) -> list[str]:
        """The statements that run a call that serves host functions and leave its data in `data`."""
        call = m["call"]
        kind = call["kind"]
        if kind == "handlers":
            register = m.get("register_field") or next((p.get("register_field") for p, _ in self.function_params(m) if p.get("register_field")), None) or "registered_handlers"
            return [f"    body.set({lit(register)}, Wire.listOf(Wire::str).apply(names));\n"
                    "    ObjectNode envelope = Wire.object();\n"
                    "    envelope.put(\"operation\", operation);\n    envelope.set(\"payload\", body);\n"
                    f"    JsonNode data = Calls.run(\"ish_ffi_call_with_completion_handlers\", envelope, new Session(routes, {fallback}, allowAsync, List.of()), cancel, 0);\n"]
        return self.entry_serve_lines(c, m, fallback)

    def entry_serve_lines(self, c: dict, m: dict, fallback: str) -> list[str]:
        """A callback entry or graph run: the entry point named by the description runs with the routes built above."""
        call = m["call"]
        spec = self.d["entries"].get(call["entry"].removeprefix("ish_ffi_"), {})
        entry = call.get("completion_entry") or spec.get("completion_entry") or call["entry"] + "_completion"
        lines = []
        if True:
            lines.append(f"    body.set({lit(call.get('registered_field') or 'registered_handlers')}, Wire.listOf(Wire::str).apply(names));\n")
        lines.append(f"    JsonNode data = Calls.run({lit(entry)}, body, new Session(routes, {fallback}, allowAsync, List.of()), cancel, 0);\n")
        return lines

    # ---- the typed operation layer ----
    def operations_java(self) -> str:
        parts = []
        for m in self.d["operation_methods"]:
            name, rq, rs = method_ident(m["name"]), m["request"], m["response"]
            body = self.encode_call({"k": "type", "name": rq}, "request") if rq else "null"
            call = f"Ish.call({lit(m['op'])}, {body})"
            if rs:
                parts.append(f"  static {rs} {name}({rq + ' request' if rq else ''}) {{\n    return {self.dec_call({'k': 'type', 'name': rs}, call)};\n  }}\n\n")
            else:
                parts.append(f"  static JsonNode {name}({rq + ' request' if rq else ''}) {{\n    return {call};\n  }}\n\n")
        return (head() + ALL_IMPORTS + javadoc("The typed operation layer: one method per operation, request in, response out. Not API: the generated classes, the kernels and the conformance runners reach Rust through it.")
                + "final class Operations {\n  private Operations() {}\n\n" + "".join(parts).rstrip() + "\n}\n")
