"""Python emission of the classes: handle classes and static classes (`facades.py`), the value classes (`values.py`: `Agent`, `Tool`, ...) and the
typed operation layer the kernels and runners reach (`_operations.py`).

Everything here is spelled from the `classes` of the description (docs/design/simple-api-before-after.md is what it must say). A method body is one
call into the kernel (`call`, `call_async`): it holds the operation, the positional parameters as the members they are, and the options.
"""

from __future__ import annotations

import json
import pprint

from python_util import docstring, ident

BUILTIN_TYPES = frozenset({"list", "dict", "set", "tuple", "str", "int", "float", "bool", "bytes", "type"})
HOST_ANNOTATIONS = {"cancellation": "Cancellation", "function": "Callable", "functions_by_name": "dict[str, Callable]", "tools": "list[Tool]", "subagents": "list[Subagent]"}


class ClassesMixin:
    # ---- types of members and parameters ----
    def ann(self, p: dict, optional: bool = False) -> str:
        """The annotation of a parameter or member as the caller writes it (`types.` qualifies the generated types)."""
        kind = p.get("kind", "member")
        host = p.get("host")
        if host:
            kind, p = host["kind"], {**p, **host}
        if kind in HOST_ANNOTATIONS:
            text = {"tools": f"list[{p.get('item', 'Tool')}]", "subagents": f"list[{p.get('item', 'Subagent')}]"}.get(kind, HOST_ANNOTATIONS[kind])
            return f"{text} | None" if optional or kind == "cancellation" or not p.get("required", True) else text
        handle = p.get("handle")
        if handle:
            text = f"list[{handle['class']}]" if handle["list"] else handle["class"]
        else:
            text = self.pty(p["type"], "types.")
        return f"{text} | None" if (optional or p.get("nullable")) and not text.endswith("| None") else text

    def member(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    # ---- signatures ----
    def positional(self, m: dict) -> list[str]:
        return [f"{self.param_name(m, p)}: {self.param_ann(m, p)}" for p in m["params"]]

    def param_name(self, m: dict, p: dict) -> str:
        """The name of a positional parameter: a graph run takes the `Graph` where Rust takes its handle."""
        return ident(m["graph"]["member"]) if self.is_graph(m, p) else ident(p["name"])

    def param_ann(self, m: dict, p: dict) -> str:
        return m["graph"]["class"] if self.is_graph(m, p) else self.ann(p)

    def is_graph(self, m: dict, p: dict) -> bool:
        return bool(m.get("graph")) and p.get("kind") == "member" and p.get("key") == "graph_handle"

    def named(self, m: dict, request: str | None) -> list[str]:
        """The keyword-only host options, then the `**options` of the request's optional members."""
        ordered = sorted(m["options"]["host"], key=lambda h: h["kind"] == "cancellation")  # the document lists the functions, then the cancellation
        host = [f"{ident(h['name'])}: {self.ann(h, True)} = None" for h in ordered]
        rest = [f"**options: Unpack[types.{self.options_name(request, m['options']['names'])}]"] if m["options"]["members"] else []
        return (["*"] + host if host else []) + rest

    def signature(self, m: dict, name: str, is_async: bool, static: bool) -> str:
        positional = self.positional(m)
        slash = ["/"] if positional else []  # positional-only: the design lists `/` after every positional parameter
        params = ([] if static else ["self"]) + positional + slash + self.named(m, m.get("request"))
        return f"def {name}({', '.join(params)}) -> {self.return_ty(m)}"

    def return_ty(self, m: dict) -> str:
        r = m["result"]
        if r["kind"] == "ack":
            return "None"
        if r["kind"] == "object":
            return r["class"]
        if r["kind"] == "bare":
            text = self.pty(r["type"], "types.")
            return f"{text} | None" if r.get("nullable") and not text.endswith("| None") else text
        return self.pty(r["type"], "types.")

    # ---- calls ----
    def shape(self, c: dict, m: dict, static: bool) -> str:
        """The keyword arguments of `call`: what the kernel needs to build the request beyond the parameters."""
        call, rq = m["call"], m.get("request")
        handle_field = None if static else call.get("handle_field")
        fixed = call["fixed"] if "fixed" in call else {}
        # The request of the call is one literal, written from the description: the members it carries, its options, its positional
        # parameters, its constants and its own handle, each under its wire key (the description keeps those keys apart).
        own = ([f'({json.dumps(x["key"])}, options.get({json.dumps(x["name"])}))' for x in m["options"]["members"]]
               + [f'({json.dumps(p["key"])}, {ident(p["name"])})' for p in m["params"] if p["kind"] == "member"])
        fixed_rows = ([f'({json.dumps(x["key"])}, self._members.get({json.dumps(x["member"])}))' for x in m["carried"]]
                      + [f"({json.dumps(k)}, {v!r})" for k, v in fixed.items()]
                      + ([] if handle_field is None else [f"({json.dumps(handle_field)}, self._handle())"]))
        # The members the class carries and the call fixes are laid over the request by Rust (`agent.request.layer`), as in every SDK.
        # A required any-JSON member (`null_sent`) is always sent: None goes as JSON null (runtime.json json_codec).
        sent = tuple(x["key"] for x in [*m["options"]["members"], *(p for p in m["params"] if p["kind"] == "member")] if x.get("null_sent"))
        own_rows = f"request_rows([{', '.join(own)}]{f', sent={sent!r}' if sent else ''})"
        # The members the class holds under an option of the call (`held`) lie beneath the call's.
        held = [f'({json.dumps(x["key"])}, self._members.get({json.dumps(x["member"])}))' for x in m["held"]]
        base = f"request_rows([{', '.join(held)}])" if held else "None"
        literal = f"layered({base}, {own_rows}, request_rows([{', '.join(fixed_rows)}]))" if held or fixed_rows else own_rows
        # Every key of the shape is written for every call: the kernel reads `shape[key]` and supplies nothing.
        parts = [f"request=lambda: {literal}", f"allowed={tuple(m['options']['names'])!r}", f"cancellable={bool(m['cancellable'])}"]
        return "".join(", " + p for p in parts)

    def operation_call(self, c: dict, m: dict, static: bool, awaited: bool) -> str:
        call, rq = m["call"], m.get("request")
        params = "{" + ", ".join(f'{json.dumps(p["key"])}: {ident(p["name"])}' for p in m["params"] if p["kind"] == "member") + "}"
        options = "options" if m["options"]["members"] else "{}"
        host = "{" + ", ".join(f'{json.dumps(h["name"])}: {ident(h["name"])}' for h in m["options"]["host"]) + "}"
        fn = "await call_async" if awaited else "call"
        response = f"types.{m['response']}" if m.get("response") else "Any"
        return f'{fn}({"None" if static else "self"}, {json.dumps(call["op"])}, {params}, {options}, {host}, {response}{self.shape(c, m, static)})'

    def result_expr(self, c: dict, m: dict, call: str, awaited: bool, static: bool) -> list[str]:
        """The body lines that turn the call's decoded answer into the method's result (rule 5: one member is returned bare)."""
        r, resp = m["result"], m.get("response")
        expr = f"({call})" if awaited and r["kind"] in ("bare", "object") else call
        if r["kind"] == "ack":
            return [call]
        if r["kind"] == "bare":
            return [f"return {expr}.{ident(self.member(resp, r['field'])['name'])}"]
        if r["kind"] == "object":
            if self.d["classes"][r["class"]]["kind"] == "stream":  # a pull stream over the handle id Rust answered (the pull side only)
                lines = [f"return {r['class']}._start({self.handle_of(resp, r['handle_field'], expr)})"]
            else:
                lines = [f"answer = {expr}", f"return adopt_object({r['class']}, {self.handle_of(resp, r['handle_field'], 'answer')}, answer)"]
            return lines
        return [f"return {call}"]

    def handle_of(self, resp: str, key: str, expr: str) -> str:
        """The handle id of an answer: a member the SDK fills is read as Rust sent it, a member the answer shows is read by its name."""
        member = self.member(resp, key)
        return f"filled_member({expr}, {member['key']!r})" if member.get("render") == "filled" else f"{expr}.{ident(member['name'])}"

    def is_host_operation(self, m: dict) -> bool:
        """An operation that keeps a function on its object (`Graph.add_node`) or serves the functions stored on its object (`Graph.validate`)."""
        return m["call"]["kind"] == "operation" and (bool(m.get("stored_functions")) or any(p.get("stored") for p in m["params"]))

    def host_entries(self, m: dict) -> list[dict]:
        """The functions, tools and cancellation of a call: parameters and options that are never JSON."""
        return [p for p in m["params"] if p.get("kind") in ("function", "tools", "subagents")] + list(m["options"]["host"])

    def host_call(self, c: dict, m: dict, awaited: bool) -> str:
        """`call_host(...)`: a call that serves host functions (handlers, a callback entry, a graph run, a stored node function)."""
        call, kind = m["call"], m["call"]["kind"]
        members = {json.dumps(p["key"]): self.param_name(m, p) for p in m["params"] if p["kind"] == "member"}
        params = "{" + ", ".join(f"{k}: {v}" for k, v in members.items()) + "}"
        options = "options" if m["options"]["members"] else "{}"
        entries = self.host_entries(m)
        host = "{" + ", ".join(f'{json.dumps(h["name"])}: {ident(h["name"])}' for h in entries) + "}"
        functions = {h["name"]: (h.get("handler") or h.get("reserved"), h["signature"]) for h in entries if h["kind"] == "function" and not h.get("stored")}
        stored = any(h.get("stored") for h in entries)
        under = next((h["stored_under_response_member"] for h in entries if h.get("stored_under_response_member")), None)
        via = "store" if stored else "handlers" if kind in ("handlers", "operation") else {"callback": "callback", "graph_run": "graph"}[kind]
        tools = [h["name"] for h in entries if h["kind"] == "tools"]
        register = next((h["register_field"] for h in entries if h.get("register_field")), None)
        register_omitted = any(h.get("register_omitted_when_given") for h in entries)
        registers = next((h["registers"] for h in entries if h.get("registers")), None)
        owner_functions = bool(m.get("stored_functions")) and kind == "operation"
        if owner_functions:
            register = "registered_handlers"
        by = self.d["entries"][call["entry"].removeprefix("ish_ffi_")]["dispatch"]["by"] if kind == "callback" else None
        stored_member = next(h["stored_name_member"] for h in entries if h.get("stored_name_member")) if stored else None
        # Every key of a host call's shape is written, None or an empty table where the call has none: the kernel supplies nothing.
        extra = [f"via={via!r}", f"functions={functions!r}", f"tools={(tools[0] if tools else None)!r}", f"registers={((registers['op'], registers['kind']) if registers else None)!r}", f"register={register!r}", f"register_omitted={register_omitted}", f"by={by!r}",
                 f"graph={('graph_handle' if kind == 'graph_run' else None)!r}", f"owner_functions={owner_functions}", f"stored={stored_member!r}", f"stored_under={under!r}",
                 f"completion={((self.d['entries'][call['entry'].removeprefix('ish_ffi_')].get('completion_entry') or call['entry'] + '_completion') if kind in ('callback', 'graph_run') else None)!r}"]
        target = call["entry"] if kind in ("callback", "graph_run") else call["op"]
        fn = "await call_host_async" if awaited else "call_host"
        response = f"types.{m['response']}" if m.get("response") else "Any"
        return f'{fn}({"None" if m["static"] else "self"}, {json.dumps(target)}, {params}, {options}, {host}, {response}{self.shape(c, m, m["static"])}, {", ".join(extra)})'

    def method_py(self, c: dict, m: dict, static: bool) -> str:
        kind = m["call"]["kind"]
        if kind not in ("operation", "self_request", "handlers", "callback", "graph_run"):
            raise SystemExit(f"python emitter: {c['name']}.{m['name']}: call kind {kind!r} is not rendered yet")
        name = ident(m["name"])
        doc = m.get("doc") or f"Calls `{m['call'].get('op') or m['call'].get('entry')}`."
        out = []
        for awaited in (False, True):
            fname = name + "_async" if awaited else name
            if kind in ("operation", "self_request") and not self.is_host_operation(m):
                lines = self.result_expr(c, m, self.operation_call(c, m, static, awaited), awaited, static)
            else:
                lines = self.result_expr(c, m, self.host_call(c, m, awaited), awaited, static)
            body = "".join(f"        {line}\n" for line in lines)
            text = "async " if awaited else ""
            out.append(("    @staticmethod\n" if static else "") + f"    {text}{self.signature(m, fname, awaited, static)}:\n"
                       + docstring(doc if not awaited else f"The async version of `{m['name']}`.", "        ") + body)
        return "\n".join(reversed(out) if name in BUILTIN_TYPES else out)

    def property_py(self, p: dict) -> str:
        text = self.pty(p["type"], "types.")
        text = f"{text} | None" if p.get("optional") and not text.endswith("| None") else text
        return (f"    def {ident(p['name'])}(self) -> {text}:\n        \"\"\"The `{p['field']}` Rust answered when it created the handle.\"\"\"\n"
                f"        return created_member(self, {json.dumps(p['field'])}{self.held_hint(p['type'])})\n")

    def held_hint(self, t: dict) -> str:
        """The type a member of a kept answer is read as, as an argument: a text, number, flag or enum value is what Rust holds."""
        return f", {self.pty(t, 'types.')}" if t["k"] in ("list", "map") or (t["k"] == "type" and self.T[t["name"]]["kind"] != "enum") else ""

    def close_property_py(self, p: dict) -> str:
        return (f"    def {ident(p['name'])}(self) -> {self.pty(p['type'], 'types.')} | None:\n        \"\"\"The `{p['field']}` Rust answered to `close`; None before it, and when it holds none.\"\"\"\n"
                f"        return closed_member(self, {json.dumps(p['field'])}{self.held_hint(p['type'])})\n")

    # ---- classes ----
    def class_init(self, c: dict) -> str:
        """`Cls(positional, **options)`: a handle class keeps its members and runs its creator at once (construction can fail with Rust's error);
        a value class is its members and Rust is not called."""
        members = c.get("members", [])
        positional = [m for m in members if m.get("positional")]
        creator = c.get("creator") or {}
        request = creator.get("request") or next((m["request"] for m in c["methods"] if m["call"]["kind"] == "self_request"), None)
        params = ["self"] + [f"{ident(m['name'])}: {self.ann(m)}" + ("" if m["required"] else " = None") for m in positional]
        options = [m for m in members if not m.get("positional") and not (m.get("host") and m["host"]["kind"] != "function")]
        eager = self.eager(c)
        if options and not request:
            loose = [f"{ident(m['name'])}: {self.ann(m, True)} = None" for m in options]
            given = [f'{json.dumps(m["name"])}: {ident(m["name"])}' for m in members if not m.get("host")]
            return f"    def __init__({', '.join(params + loose)}) -> None:\n        self._members: dict[str, Any] = {{{', '.join(given)}}}\n{eager}"
        if options and request:
            params += (["/"] if len(params) > 1 else []) + [f"**options: Unpack[types.{self.options_name(request, [m['name'] for m in members if not m.get('positional')])}]"]
        given = [f'{json.dumps(m["name"])}: {ident(m["name"])}' for m in positional] + (["**options"] if options and request else [])
        # `**options` is already this call's own dict: the members of a value are the keywords it was given, as they are.
        built, typed = ("options", "Any") if given == ["**options"] else ("{" + ", ".join(given) + "}", "dict[str, Any]")
        store = "        self._functions: dict[str, Any] = {}\n" if any(p.get("stored") or p.get("registers") for m in c["methods"] for p in m["params"]) else ""
        return f"    def __init__({', '.join(params)}) -> None:\n        self._members: {typed} = {built}\n{store}{eager}"

    def declared(self, c: dict) -> list[str]:
        """The names the constructor of a class takes by keyword; none for a class whose constructor takes nothing by keyword."""
        members = c.get("members", [])
        options = [m for m in members if not m.get("positional") and not (m.get("host") and m["host"]["kind"] != "function")]
        creator = c.get("creator") or {}
        request = creator.get("request") or next((m["request"] for m in c["methods"] if m["call"]["kind"] == "self_request"), None)
        positional = [] if options and request else [ident(m["name"]) for m in members if m.get("positional")]  # positional-only otherwise
        sends_extra = self.d["types"].get(request or "", {}).get("extra") == "send"
        return positional + [ident(m["name"]) for m in options] + (["extra"] if options and sends_extra else [])

    def eager(self, c: dict) -> str:
        """The creator runs in the constructor of a handle a caller builds (`constructible`); a handle a call returns is adopted, never constructed."""
        creator = c.get("creator") or {}
        return "        self._open()\n" if c["kind"] == "handle" and c.get("constructible") and creator.get("kind") in ("operation", "entry") else ""

    def open_method(self, c: dict) -> str:
        creator = c["creator"]
        kind = creator["kind"]
        renames = {m["name"]: m["key"] for m in c.get("members", []) if m.get("key") and m["name"] != m["key"]}
        if kind == "operation":
            functions = tuple(m["name"] for m in c.get("members", []) if m.get("host") and m["host"]["kind"] == "function")
            alt = "{" + ", ".join(f"{a['when_member']!r}: {{'entry': {a['completion_entry']!r}, 'response': types.{a['response']}, 'closed': {a['close_notice']!r}, "
                                  f"'request': {a['request']!r}, 'members': {tuple(f['name'] for f in self.d['types'][a['request']]['fields'])!r}}}" for a in creator.get("alternatives", [])) + "}"
            only = [m["name"] for m in c.get("members", []) if m.get("carried_only")]
            sent = f"{{name: value for name, value in self._members.items() if name not in {tuple(only)!r}}}  # disjoint: held-members\n        " if only else "self._members"
            return (f"\n    def _open(self) -> None:\n        open_operation(self, {json.dumps(creator['op'])}, {sent}, types.{creator['response']}, "
                    f"{renames!r}, {functions!r}, {alt})\n")
        if kind == "borrowed":
            return f"\n    def _handle(self) -> str:\n        return self._members[{json.dumps(creator['member'])}]._handle()\n"
        if kind == "entry":
            functions = {m["name"]: m["host"]["signature"] for m in c["members"] if m.get("host") and m["host"].get("route")}
            if functions:
                return (f"\n    def _open(self) -> None:\n        open_functions(self, {json.dumps(creator['completion_entry'])}, self._members, "
                        f"{functions!r}, {json.dumps(creator['names_member'])}, {json.dumps(creator['close_notice'])})\n")
            item = next(x for x in c["members"] if x.get("host") and x["host"]["kind"] in ("tools", "subagents"))
            nested = {m["name"]: [m["wire_parent"], m["key"]] for m in c["members"] if m.get("wire_parent") and not m.get("host")}
            return (f"\n    def _open(self) -> None:\n        open_entry(self, {json.dumps(creator['completion_entry'])}, self._members, "
                    f"{json.dumps(item['name'])}, {json.dumps(item['host']['wire'])}, {json.dumps(creator['close_notice'])}, {nested!r})\n")
        raise SystemExit(f"python emitter: {c['name']}: creator kind {kind!r} is not rendered yet")

    def class_py(self, c: dict) -> str:
        n = c["name"]
        static = c["kind"] == "static"
        owns = c["kind"] == "handle" or ((c.get("creator") or {}).get("kind") == "borrowed" and bool(c.get("close")))
        head = f"\n\nclass {n}{'(Object)' if owns else ''}:\n" + docstring(c["doc"] or f"The {n} class.", "    ")
        parts = []
        if not static:
            declared = self.declared(c)
            if declared:
                head = f"\n\n@declares({', '.join(json.dumps(name) for name in declared)})\n" + head.lstrip("\n")
            parts.append(self.class_init(c))
        if owns or (c.get("creator") or {}).get("kind") == "borrowed":
            parts.append(self.open_method(c))
        if owns and c.get("close"):
            parts.append("    def close(self) -> None:\n        \"\"\"Releases the Rust handle, when there is one. Idempotent; a later call fails with Rust's `handle_closed` error.\"\"\"\n        Object.close(self)\n")
        elif c.get("close"):
            parts.append("    def close(self) -> None:\n        \"\"\"Releases nothing: this class holds no Rust handle.\"\"\"\n        return None\n\n    async def close_async(self) -> None:\n        \"\"\"The async version of `close`.\"\"\"\n        return None\n")
        parts += [self.property_py(p) for p in c.get("properties", [])]
        parts += [self.close_property_py(p) for p in c.get("close_properties", [])]
        parts += [self.property_py(p) for p in c.get("shadowed_properties", [])]
        # A method named like a builtin type (`list`) is defined after every other member of the class: an annotation `list[...]` below
        # its definition would name the method for the type checkers.
        methods = sorted(c["methods"], key=lambda m: ident(m["name"]) in BUILTIN_TYPES)
        parts += [self.method_py(c, m, static or m["static"]) for m in methods]
        return head + "\n".join(p.rstrip("\n") + "\n" for p in parts if p.strip())

    def public_classes(self, kinds: tuple[str, ...]) -> list[dict]:
        return [c for c in self.d["classes"].values() if c["kind"] in kinds and not c.get("internal")]

    def facade_classes(self) -> list[dict]:
        return [c for c in self.public_classes(("handle", "static", "value")) if c["name"] not in self.VALUE_CLASSES]

    def facade_names(self) -> str:
        return ", ".join(sorted(c["name"] for c in self.facade_classes()))

    def value_names(self) -> str:
        return ", ".join(sorted(n for n in self.VALUE_CLASSES if n in self.d["classes"]))

    def facades_py(self) -> str:
        classes = self.facade_classes()
        head = ("# ruff: noqa\nfrom __future__ import annotations\n\nfrom typing import TYPE_CHECKING, Any, Callable\n\n"
                "from . import types\n"
                "from .streams import " + ", ".join(sorted(c["name"] for c in self.d["classes"].values() if c["kind"] == "stream")) + "\n"
                "from ._kernel import Cancellation, Object, adopt_object, request_rows, call, call_async, call_host, call_host_async, closed_member, created_member, filled_member, in_thread, layered, declares, open_entry, open_functions, open_operation\n\n"
                f"if TYPE_CHECKING:\n    from typing_extensions import Unpack\n\n    from .values import {self.value_names()}\n")
        return head + "".join(self.class_py(c) for c in sorted(classes, key=lambda c: c["name"]))

    VALUE_CLASSES = ("Agent", "Tool", "AsyncTool", "Subagent", "AsyncSubagent")

    # ---- value classes: Agent, Tool, Subagent ----
    def field_line(self, m: dict, kw_only_all: bool) -> str:
        required = m.get("required") and (m.get("positional") or (m.get("host") and m["host"].get("kind") == "function")) and not kw_only_all
        name, ann = ident(m["name"]), self.ann(m, optional=not required)
        if required:
            return f"    {name}: {ann}\n"
        if m.get("positional") and not kw_only_all:
            return f"    {name}: {ann} = None\n"
        return f"    {name}: {ann} = None\n" if kw_only_all else f"    {name}: {ann} = field(default=None, kw_only=True)\n"

    def value_py(self, c: dict) -> str:
        n = c["name"]
        agent = n == "Agent"
        extends = c.get("extends")
        # an asynchronous kind exists to run an asynchronous function, so it requires the one its base may do without: declared again, without the default
        narrowed = [m for m in self.d["classes"][extends]["members"] if m.get("host") and m["host"]["kind"] == "function" and not m["required"]] if extends else []
        head = f"\n\n@dataclass(kw_only=True)\nclass {n}:\n" if agent else f"\n\n{'@dataclass' if narrowed or not extends else ''}\nclass {n}{f'({extends})' if extends else ''}:\n"
        head = head.replace("\n\n\nclass", "\n\nclass")
        if "@dataclass" in head:
            head = head.replace("\n\n@dataclass", "\n\n@declares()\n@dataclass", 1)
        out = [head, docstring(c["doc"] or f"The {n} value.", "    "), "\n"]
        # `field()`: without it the dataclass would take the default its base left on the class
        out += [f"    {ident(m['name'])}: {self.ann({**m, 'required': True})} = field()\n" for m in narrowed]
        if not extends:
            members = c["members"]
            out += [self.field_line(m, agent) for m in members]
            wire = ", ".join(f"({json.dumps(ident(m['name']))}, {json.dumps(m['key'])})" for m in members if not m.get("host") and m.get("key"))
            out.append(f"    _WIRE: ClassVar[tuple[tuple[str, str], ...]] = ({wire}{',' if wire else ''})\n")
            if agent:
                # Every Agent member and every other option of a run (history, approved_actions, ...: not Agent members) goes to Rust under its wire key.
                members_by_name = {ident(m["name"]) for m in members if not m.get("host") and m.get("key")}
                keys = [(ident(m["name"]), m["key"]) for m in members if not m.get("host") and m.get("key")]
                run_options = next(x for x in c["methods"] if x["name"] == "run")["options"]["members"]
                keys += [(ident(o["name"]), o["key"]) for o in run_options if not o.get("host") and ident(o["name"]) not in members_by_name]
                out.append(f"    _OPTIONS: ClassVar[tuple[tuple[str, str], ...]] = ({', '.join(f'({json.dumps(n)}, {json.dumps(k)})' for n, k in keys)},)\n")
                # The per-run overrides a run accepts: every Agent member (host members too: tools, subagents, handlers) and every run-only option, as in the other SDKs.
                names = list(dict.fromkeys([ident(m["name"]) for m in members] + [ident(o["name"]) for o in run_options]))
                out.append(f"    _OVERRIDES: ClassVar[tuple[str, ...]] = ({', '.join(json.dumps(n) for n in names)},)\n")
            if not agent:
                out.append("    is_async: ClassVar[bool] = False\n")
        else:
            out.append("    is_async: ClassVar[bool] = True\n")
        secret = tuple(ident(m["name"]) for m in (c["members"] if not extends else []) if m.get("secret"))
        if secret:
            pairs = tuple(ident(m["name"]) for m in c["members"] if m.get("pairs") and not extends)
            out.append(f"\n    def __repr__(self) -> str:\n        return _redacted_repr(self, {secret!r}{f', {pairs!r}' if pairs else ''})\n")
        if agent:
            out.append(self.agent_methods(c))
        return "".join(out)

    def session_bodies(self, m: dict) -> tuple[str, str]:
        """The bodies of an Agent method that sends the agent with its parameters and options (`session.*`): the composed agent goes under
        `members_key`, the handle of its functions under `host_key`, the parameters flat, each option under its wire parent when it has one."""
        call, r = m["call"], m["result"]
        sessions = self.d["runtime"]["agent"]["sessions"]
        host = (sessions["entry"], sessions["closed_notice"])
        flat = [f'({json.dumps(p["key"])}, {ident(p["name"])})' for p in m["params"] if p["kind"] == "member"]
        nested: dict[str, list[str]] = {}
        for o in m["options"]["members"]:
            row = f'({json.dumps(o["key"])}, options.get({json.dumps(o["name"])}))'
            (nested.setdefault(o["wire_parent"], []) if o.get("wire_parent") else flat).append(row)
        parents = "{" + ", ".join(f"{json.dumps(k)}: [{', '.join(v)}]" for k, v in nested.items()) + "}"
        options = "options" if m["options"]["members"] else "{}"
        args = f'self, {call["op"]!r}, {call["members_key"]!r}, {call["host_key"]!r}, {host!r}, _FIELDS, [{", ".join(flat)}], {parents}, types.{m["response"]}, {options}, {tuple(m["options"]["names"])!r}'
        if r["kind"] == "ack":
            return f"        agent_operation({args}, lambda _answer: None)\n", f"        await agent_operation_async({args}, lambda _answer: None)\n"
        if r["kind"] == "whole":
            take = "lambda answer: answer"
        elif r["kind"] == "bare":
            take = f'lambda answer: answer.{ident(r["name"])}'
        else:
            take = f'lambda answer: adopt_object({r["class"]}, {self.handle_of(m["response"], r["handle_field"], "answer")}, answer)'
        return f"        return agent_operation({args}, {take})\n", f"        return await agent_operation_async({args}, {take})\n"

    def agent_methods(self, c: dict) -> str:
        out = []
        for m in c["methods"]:
            name = m["name"]
            first = [f"{ident(p['name'])}: {self.ann(p)}" for p in m["params"]]
            cancel = ["*", "cancellation: Cancellation | None = None"] if m["options"]["host"] else []
            kwargs = [f"**overrides: Unpack[types.{self.options_name(m['request'], m['options']['names'])}]"] if m["options"]["members"] else []
            slash = ["/"] if first else []
            if m["call"]["kind"] == "self_request" and name != "validate":
                kwargs = [f"**options: Unpack[types.{self.options_name(m['request'], m['options']['names'])}]"] if m["options"]["members"] else []
            sig = ", ".join(["self"] + first + slash + cancel + kwargs)
            ret = self.return_ty(m)
            doc = m.get("doc") or f"Calls `{name}`."
            if name == "validate":
                body, abody = "        validate_agent(self, _FIELDS)\n", "        await in_thread(validate_agent, self, _FIELDS)\n"
            elif m["call"]["kind"] == "self_request":
                body, abody = self.session_bodies(m)
            else:
                fn = {"run": "run_agent", "stream": "stream_agent"}[name]
                extra = ", AgentStream" if name == "stream" else ""
                body = f'        return {fn}(self, prompt, overrides, cancellation, _FIELDS, None{extra})\n'
                abody = f'        return await {fn}_async(self, prompt, overrides, cancellation, _FIELDS{extra})\n'
            out.append(f"\n    def {name}({sig}) -> {ret}:\n{docstring(doc, '        ')}{body}")
            out.append(f"\n    async def {name}_async({sig}) -> {ret}:\n{docstring(f'The async version of `{name}`.', '        ')}{abody}")
        return "".join(out)

    def values_py(self) -> str:
        order = [n for n in ("Tool", "AsyncTool", "Subagent", "AsyncSubagent", "Agent") if n in self.d["classes"]]
        fields = pprint.pformat(self.d["runtime"]["agent"]["members"], width=150, sort_dicts=False)
        head = ("# ruff: noqa\nfrom __future__ import annotations\n\nfrom dataclasses import dataclass, field\nfrom typing import TYPE_CHECKING, Any, Callable, ClassVar\n\n"
                "from . import types\nfrom .types import _redacted_repr\nfrom .facades import AgentHttpServer, AgentSession\nfrom .streams import AgentStream\nfrom ._kernel import Cancellation, adopt_object, declares, agent_operation, agent_operation_async, filled_member, in_thread, run_agent, run_agent_async, stream_agent, stream_agent_async, validate_agent\n\n"
                f"if TYPE_CHECKING:\n    from typing_extensions import Unpack\n\n    from .facades import {self.facade_names()}\n    from .types import AgentRunResponse, ModelConfig\n\n"
                f"_FIELDS: list[dict[str, Any]] = {fields}\n")
        return head + "".join(self.value_py(self.d["classes"][n]) for n in order)
