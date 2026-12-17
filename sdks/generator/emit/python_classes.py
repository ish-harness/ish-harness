"""Python emission of the classes: facades, entry classes, the agent entry points and the stream."""

from __future__ import annotations

import json

from python_util import BANNER, context_methods, docstring, ident, pascal_words


class ClassesMixin:
    # ---- shared pieces ----
    def has_key(self, struct: str | None, key: str) -> bool:
        return bool(struct) and any(f["key"] == key for f in self.T[struct]["fields"])

    def member(self, struct: str, key: str) -> dict:
        return next(f for f in self.T[struct]["fields"] if f["key"] == key)

    def literal(self, struct: str, key: str, value) -> str:
        f = self.member(struct, key)
        if f["type"]["k"] not in ("boolean", "string", "type"):
            raise SystemExit(f"fixed value for {struct}.{key} of type {f['type']}")
        return repr(value)

    def result_type(self, resp: str | None, result: dict) -> tuple[str, str]:
        """(Python return type, expression turning `response` into it)."""
        if result["kind"] == "ack":
            return "None", "None"
        if result["kind"] == "whole":
            return self.resp_ty(resp), "response"
        f = self.member(resp, result["field"])
        ty, _ = self.field_ty(self.T[resp], f)
        return ty, f"response.{ident(f['name'])}"

    def fixed_members(self, request_type: str | None, fixed: dict, owner, with_handle: bool = True) -> list[str]:
        """`"wire_key": value` pairs of the handle and the fixed members of one request."""
        pairs = []
        if request_type is None:
            return pairs
        if with_handle and owner.get("handle_field") and self.has_key(request_type, owner["handle_field"]):
            pairs.append(f'{json.dumps(owner["handle_field"])}: self.handle_id()')
        for key, value in fixed.items():
            pairs.append(f'{json.dumps(key)}: {self.literal(request_type, key, value)}')
        return pairs

    def default_pairs(self, request_type: str | None, owner) -> list[str]:
        """`(wire_key, option_attr)` pairs: the facade's option values a request that leaves the member unset gets."""
        if request_type is None:
            return []
        return [f'({json.dumps(i["key"])}, "{ident(i["name"])}")'
                for i in owner.get("constructor_fields", []) + owner.get("request_defaults", []) if self.has_key(request_type, i["key"])]

    def layer_defaults(self, request_type: str | None, owner) -> str:
        defaults = self.default_pairs(request_type, owner)
        return f", self._options, ({', '.join(defaults)},)" if defaults else ""

    def fill(self, request_type: str | None, fixed: dict, owner, with_handle: bool = True) -> str:
        """The expression of the request a method sends: `request` itself or layered via `agent.request.layer`."""
        pairs = self.fixed_members(request_type, fixed, owner, with_handle)
        defaults = self.default_pairs(request_type, owner)
        if not pairs and not defaults:
            return "request"
        extra = f", self._options, ({', '.join(defaults)},)" if defaults else ""
        return f"layered(self._client, request, {{{', '.join(pairs)}}}{extra})" if pairs else f"layered(self._client, request, None{extra})"

    def opt_ty(self, t: dict) -> str:
        """Type a facade options struct keeps a value in: an enum is kept as its text (any string is valid)."""
        if t["k"] == "type" and self.T[t["name"]]["kind"] == "enum":
            return "str"
        return self.pty(t)

    # ---- facades ----
    def facade_py(self, f: dict) -> str:
        n = f["name"]
        opt_items = f["constructor_fields"] + f["request_defaults"]
        has_opts = bool(opt_items)
        out = []
        if has_opts:
            fields = "".join(f"    {ident(i['name'])}: {self.opt_ty(i['type'])} | None = None\n" for i in opt_items)
            out.append(f"\n\n@dataclass(kw_only=True)\nclass {n}Options:\n    \"\"\"Values the constructor of `{n}` carries and a request that leaves them unset gets.\"\"\"\n\n{fields}")
        creator = f["creator"]
        opts_param = f", options: {n}Options" if has_opts else ""
        opts_arg = ", options" if has_opts else ""
        out.append(f"\n\nclass {n}:\n" + docstring(f"The {n} class: {('owns the ' + f['handle_kind'] + ' handle') if f['handle_kind'] else ('uses the ' + str(f['owner_kind']) + ' handle') if f['owner_kind'] else 'has no handle'}.", "    "))
        body = []
        if creator:
            rq, rs = creator["request"], creator["response"]
            body.append(f"    @classmethod\n    def create(cls, client: %%CLIENT%%, request: {rq}{opts_param}) -> {n}:\n"
                        f"        \"\"\"Creates the handle (`{creator['op']}`) and owns it.\"\"\"\n"
                        f"        response = client._call({json.dumps(creator['op'])}, request, {rs})\n"
                        f"        return bind(cls, client, created_handle(response), True, response{opts_arg})\n\n"
                        f"    @classmethod\n    async def create_async(cls, client: %%CLIENT%%, request: {rq}{opts_param}) -> {n}:\n"
                        f"        \"\"\"The async version of `create`.\"\"\"\n        return await in_thread(cls.create, client, request{opts_arg})\n\n")
        if f["handle_kind"]:
            body.append(f"    @classmethod\n    def attach(cls, client: %%CLIENT%%, handle: str{opts_param}) -> {n}:\n"
                        f"        \"\"\"Wraps a handle the host already holds; `close` releases it.\"\"\"\n        return bind(cls, client, handle, True, None{opts_arg})\n\n")
        if f["uses_handle"]:
            body.append(f"    @classmethod\n    def borrow(cls, client: %%CLIENT%%, handle: str{opts_param}) -> {n}:\n"
                        f"        \"\"\"Borrows a handle another class owns; `close` never releases it.\"\"\"\n        return bind(cls, client, handle, False, None{opts_arg})\n\n")
        if not f["handle_kind"] and not f["uses_handle"] and not creator:
            body.append(f"    def __init__(self, client: %%CLIENT%%{opts_param}) -> None:\n"
                        f"        \"\"\"A {n} over the client: it has no handle of its own, so `close` releases nothing.\"\"\"\n"
                        f"        self._client, self._cell = client, HandleCell(\"\", False, {json.dumps(n)})\n"
                        f"        self._created, self._options, self._engine = None, {'options' if has_opts else 'None'}, None\n\n")
        body.append("    def handle_id(self) -> str:\n        \"\"\"The handle this class is bound to.\"\"\"\n        return self._cell.id()\n\n"
                    "    def close(self) -> None:\n        \"\"\"Releases the handle (`handle.close`) when this class owns it. Idempotent; later calls fail with Rust's `handle_closed` error.\"\"\"\n        self._cell.close()\n\n"
                    "    async def close_async(self) -> None:\n        \"\"\"The async version of `close`.\"\"\"\n        await in_thread(self.close)\n\n" + context_methods(n))
        if f["host_engine"]:
            body.append(f"    def with_engine(self, engine: ToolHandler) -> {n}:\n        \"\"\"Installs the `{f['host_engine']}` handler the methods that take one use when given none.\"\"\"\n"
                        f"        self._engine = engine\n        return self\n\n")
        for p in f["properties"]:
            mf = self.member(creator["response"], p["field"])
            base = self.pty(mf["type"])
            # every property is optional in every SDK: the creator's answer has only optional members, and there is none for an attached handle
            body.append(f"    def {ident(p['name'])}(self) -> {base} | None:\n        \"\"\"`{p['field']}` of the creator's answer; None when it has none (an attached or borrowed handle).\"\"\"\n"
                        f"        return getattr(self._created, {json.dumps(ident(mf['name']))}, None)\n\n")
        for m in f["methods"]:
            body.append(self.facade_method(f, m))
        for c in f["callback_methods"]:
            body.append(self.callback_method(f, c))
        for m in f["dynamic_handler_methods"]:
            body.append(self.dynamic_method(f, m))
        if f["graph"]:
            body.append(self.graph_methods(f))
        out.append("".join(body).rstrip() + "\n")
        return "".join(out)

    def facade_method(self, f: dict, m: dict) -> str:
        name, rq = ident(m["name"]), m["request"] or "Any"
        rt, extract = self.result_type(m["response"], m["result"])
        if m["handlers"] or m["cancellable"]:
            return self.handler_method(f, m, name, rq, rt, extract)
        call = f"self._client._call({json.dumps(m['op'])}, {self.fill(m['request'], m['fixed'], f)}, {self.resp_ty(m['response'])})"
        tail = f"        {call}\n        return None\n\n" if extract == "None" else (f"        response = {call}\n        return {extract}\n\n" if extract != "response" else f"        return {call}\n\n")
        return (f"    def {name}(self, request: {rq}) -> {rt}:\n{docstring(m['doc'] or f'Calls `{m['op']}`.', '        ')}{tail}"
                f"    async def {name}_async(self, request: {rq}) -> {rt}:\n        \"\"\"The async version of `{m['name']}`.\"\"\"\n        return await in_thread(self.{name}, request)\n\n")

    def handler_params(self, names: list[str]) -> tuple[str, str]:
        """(the optional handler parameters of a signature, the same names as arguments)."""
        return "".join(f", {n}: ToolHandler | None = None" for n in names), "".join(f", {n}" for n in names)

    def impl_params(self, names: list[str]) -> str:
        return "".join(f", {n}: ToolHandler | None" for n in names)

    def handler_method(self, f, m, name, rq, rt, extract) -> str:
        params, use = self.handler_params(m["handlers"])
        engine = f.get("host_engine")
        reserved = ", ".join(f'"{h}": {h} or self._engine' if engine == h else f'"{h}": {h}' for h in m["handlers"])
        send = self.fill(m["request"], m["fixed"], f)
        run = f"run_handlers(self._client, {json.dumps(m['op'])}, {send}, {{{reserved}}}, cancellation, loop)" if m["handlers"] else f"run_operation(self._client, {json.dumps(m['op'])}, {send}, cancellation, loop)"
        body = f"        response = decode({self.resp_ty(m['response'])}, {run})\n"
        body += "        return None\n" if extract == "None" else f"        return {extract}\n"
        return (f"    def _{name}_impl(self, request: {rq}{self.impl_params(m['handlers'])}, cancellation: Cancellation | None, loop: Any) -> {rt}:\n{body}\n"
                f"    def {name}(self, request: {rq}{params}, cancellation: Cancellation | None = None) -> {rt}:\n{docstring(m['doc'] or f'Calls `{m['op']}` with the handlers it names (each optional).', '        ')}"
                f"        return self._{name}_impl(request{use}, cancellation, None)\n\n"
                f"    async def {name}_async(self, request: {rq}{params}, cancellation: Cancellation | None = None) -> {rt}:\n        \"\"\"The async version of `{m['name']}`.\"\"\"\n"
                f"        return await offload(cancellation, self._{name}_impl, request{use})\n\n")

    def callback_method(self, f: dict, c: dict) -> str:
        name, rq = ident(c["name"]), c["request"]
        rt, extract = self.result_type(c["response"], c["result"])
        entry = self.d["entries"][c["entry"].removeprefix("ish_ffi_")]
        completion = entry["completion_entry"] or c["entry"] + "_completion"
        by = (entry["dispatch"] or {}).get("by")
        reg_field = (entry["dispatch"] or {}).get("registered_field")
        reserved = [r.removeprefix("__ish_") for r in c["reserved"]]
        params = "".join(f", {r}: ToolHandler | None = None" for r in reserved)
        use = "".join(f", {r}" for r in reserved)
        table = "{" + ", ".join(f'"__ish_{r}": {r}' for r in reserved) + "}"
        send = self.fill(rq, {}, f)
        lines = f"        request = wire({send})\n        reserved = {table}\n"
        if reg_field and self.has_key(rq, reg_field):
            if by and self.has_key(rq, by):
                primary = f"request.get({json.dumps(by)})"
            else:
                primary = "None"
            lines += f"        request = with_member(request, {json.dumps(reg_field)}, registered({primary}, reserved))\n"
        lines += f"        data = run_call(self._client, {json.dumps(completion)}, request, handler._route(), routes_of(reserved), cancellation, loop)\n"
        lines += f"        return decode({self.resp_ty(c['response'])}, data)\n"
        return (f"    def _{name}_impl(self, request: {rq}, handler: ToolHandler{self.impl_params(reserved)}, cancellation: Cancellation | None, loop: Any) -> {rt}:\n{lines}\n"
                f"    def {name}(self, request: {rq}, handler: ToolHandler{params}, cancellation: Cancellation | None = None) -> {rt}:\n{docstring(f'Runs the host callback entry point `{c['entry']}`: the request, the host handler that serves every callback and the cancellation token.', '        ')}"
                f"        return self._{name}_impl(request, handler{use}, cancellation, None)\n\n"
                f"    async def {name}_async(self, request: {rq}, handler: ToolHandler{params}, cancellation: Cancellation | None = None) -> {rt}:\n        \"\"\"The async version of `{c['name']}`.\"\"\"\n"
                f"        return await offload(cancellation, self._{name}_impl, request, handler{use})\n\n")

    def dynamic_method(self, f: dict, m: dict) -> str:
        name, rq = ident(m["name"]), m["request"]
        rt, extract = self.result_type(m["response"], m["result"])
        send = self.fill(rq, {}, f)
        body = f"        response = decode({self.resp_ty(m['response'])}, run_handlers(self._client, {json.dumps(m['op'])}, {send}, handlers, cancellation, loop))\n"
        body += "        return None\n" if extract == "None" else f"        return {extract}\n"
        return (f"    def _{name}_impl(self, request: {rq}, handlers: dict[str, ToolHandler], cancellation: Cancellation | None, loop: Any) -> {rt}:\n{body}\n"
                f"    def {name}(self, request: {rq}, handlers: dict[str, ToolHandler], cancellation: Cancellation | None = None) -> {rt}:\n"
                f"{docstring(f'Runs `{m['op']}` with one host handler per registered name (the names `register` answered).', '        ')}"
                f"        return self._{name}_impl(request, handlers, cancellation, None)\n\n"
                f"    async def {name}_async(self, request: {rq}, handlers: dict[str, ToolHandler], cancellation: Cancellation | None = None) -> {rt}:\n        \"\"\"The async version of `{m['name']}`.\"\"\"\n"
                f"        return await offload(cancellation, self._{name}_impl, request, handlers)\n\n")

    def graph_methods(self, f: dict) -> str:
        g = f["graph"]
        rq, rs = g["run_request"], g["run_response"]
        vrq, vrs = g["validate_request"], g["validate_response"]
        completion = self.d["entries"][g["run_entry"].removeprefix("ish_ffi_")]["completion_entry"] or g["run_entry"] + "_completion"
        return (f"    def validate_graph(self, request: {vrq}) -> {vrs}:\n        \"\"\"Validates a graph definition or a graph builder handle (`{g['validate_op']}`).\"\"\"\n"
                f"        return self._client._call({json.dumps(g['validate_op'])}, {self.fill(vrq, {}, f)}, {vrs})\n\n"
                f"    async def validate_graph_async(self, request: {vrq}) -> {vrs}:\n        \"\"\"The async version of `validate_graph`.\"\"\"\n        return await in_thread(self.validate_graph, request)\n\n"
                f"    def _run_graph_impl(self, request: {rq}, handlers: dict[str, ToolHandler], fallback: ToolHandler | None, cancellation: Cancellation | None, loop: Any) -> {rs}:\n"
                f"        request = {self.fill(rq, {}, f)}\n"
                f"        if fallback is None:\n            request = with_member(request, \"registered_handlers\", list(handlers))\n"
                f"        data = run_call(self._client, {json.dumps(completion)}, request, route_or_none(fallback), routes_of(handlers), cancellation, loop)\n"
                f"        return decode({rs}, data)\n\n"
                f"    def run_graph(self, request: {rq}, handlers: dict[str, ToolHandler], fallback: ToolHandler | None = None, cancellation: Cancellation | None = None) -> {rs}:\n"
                f"        \"\"\"Runs the graph with one step handler per node handler name, an optional fallback handler and the cancellation token.\"\"\"\n"
                f"        return self._run_graph_impl(request, handlers, fallback, cancellation, None)\n\n"
                f"    async def run_graph_async(self, request: {rq}, handlers: dict[str, ToolHandler], fallback: ToolHandler | None = None, cancellation: Cancellation | None = None) -> {rs}:\n"
                f"        \"\"\"The async version of `run_graph`.\"\"\"\n        return await offload(cancellation, self._run_graph_impl, request, handlers, fallback)\n\n")

    def facades_py(self) -> str:
        head = (BANNER + '# ruff: noqa\n"""The facade classes: one class per Rust handle kind (and the stateless helpers), with the typed methods of its operations."""\n\n'
                "from __future__ import annotations\n\nimport dataclasses\nfrom dataclasses import dataclass\nfrom typing import TYPE_CHECKING, Any\n\n"
                "from ._kernel import (Cancellation, HandleCell, bind, created_handle, decode, in_thread, layered, with_member, offload, registered, require,\n"
                "                       route_or_none, routes_of, run_call, run_handlers, run_operation, wire)\n"
                "from .handlers import ToolHandler\nfrom .types import *\n\n"
                "if TYPE_CHECKING:\n    from .client import %%CLIENT%%\n")
        return head + "".join(self.facade_py(f) for f in self.d["facades"].values())

    # ---- entry classes (fleet, HTTP server), the persistence connector and the agent entry points ----
    def entry_class_py(self, c: dict) -> str:
        n = c["name"]
        owner = {"handle_field": "handle", "constructor_fields": [], "request_defaults": []}
        methods = []
        for m in c["methods"]:
            rq = m["request"] or "Any"
            rt, extract = self.result_type(m["response"], m["result"])
            call = f"self._client._call({json.dumps(m['op'])}, {self.fill(m['request'], {}, owner)}, {self.resp_ty(m['response'])})"
            tail = f"        {call}\n        return None\n\n" if extract == "None" else (f"        response = {call}\n        return {extract}\n\n" if extract != "response" else f"        return {call}\n\n")
            methods.append(f"    def {ident(m['name'])}(self, request: {rq}) -> {rt}:\n{docstring(m['doc'] or f'Calls `{m['op']}`.', '        ')}{tail}"
                           f"    async def {ident(m['name'])}_async(self, request: {rq}) -> {rt}:\n        \"\"\"The async version of `{m['name']}`.\"\"\"\n        return await in_thread(self.{ident(m['name'])}, request)\n\n")
        return (f"\n\nclass {n}:\n{docstring(c['doc'], '    ')}\n"
                f"    def opened(self) -> {c['response']}:\n        \"\"\"The typed answer of the open call, as Rust answered it.\"\"\"\n        return self._created\n\n"
                "    def handle_id(self) -> str:\n        \"\"\"The handle of the opened object.\"\"\"\n        return self._cell.id()\n\n"
                "    def close(self) -> None:\n        \"\"\"Releases the handle (`handle.close`); Rust ends the host session with its closed notice. Idempotent.\"\"\"\n        self._cell.close()\n\n"
                "    async def close_async(self) -> None:\n        \"\"\"The async version of `close`.\"\"\"\n        await in_thread(self.close)\n\n"
                + context_methods(n) + "".join(methods).rstrip() + "\n")

    def entry_open_method(self, c: dict) -> str:
        n, h = c["name"], c["handlers"]
        names = ident(self.member(c["request"], h["names_field"])["name"])
        return (f"    def {c['open']}(self, request: {c['request']}, handlers: dict[str, ToolHandler]) -> {n}:\n"
                f"{docstring(f'{c['doc']} The handlers names are the request {h['names_field']}.', '        ')}"
                f"        return _open_entry(self, {n}, {json.dumps(c['entry'])}, dataclasses.replace(request, {names}=list(handlers)), handlers, {json.dumps(c['close_notice'])}, {c['response']})\n\n"
                f"    async def {c['open']}_async(self, request: {c['request']}, handlers: dict[str, ToolHandler]) -> {n}:\n        \"\"\"The async version of `{c['open']}`.\"\"\"\n"
                f"        return await in_thread(self.{c['open']}, request, handlers)\n\n")

    def connector_open_method(self) -> str:
        c = self.d["connector"]
        resp = self.d["entries"][c["spec_entry"].removeprefix("ish_ffi_")]["response"]
        return (f"    def {c['open']}(self, request: {c['request']}, storage: StorageHandler, storage_close: StorageCloseHandler | None = None) -> PersistenceStore:\n"
                f"        \"\"\"{c['doc']}\"\"\"\n"
                f"        return _open_connector(self, PersistenceStore, {json.dumps(c['entry'])}, request, storage, storage_close, {json.dumps(c['close_notice'])}, {resp})\n\n"
                f"    async def {c['open']}_async(self, request: {c['request']}, storage: StorageHandler, storage_close: StorageCloseHandler | None = None) -> PersistenceStore:\n"
                f"        \"\"\"The async version of `{c['open']}`.\"\"\"\n        return await in_thread(self.{c['open']}, request, storage, storage_close)\n\n")

    def agent_client_methods(self) -> str:
        out = ["\n\n"]
        out.append("    def agent_run(self, request: AgentRunRequest, handlers: AgentHandlers, cancellation: Cancellation | None = None) -> AgentRunResponse:\n"
                   "        \"\"\"Runs the agent (`agent.run`): the request, the handlers and the cancellation token.\"\"\"\n"
                   "        return agent_run_impl(self, request, handlers, cancellation, None)\n\n"
                   "    async def agent_run_async(self, request: AgentRunRequest, handlers: AgentHandlers, cancellation: Cancellation | None = None) -> AgentRunResponse:\n"
                   "        \"\"\"The async version of `agent_run`.\"\"\"\n        return await offload(cancellation, agent_run_impl, self, request, handlers)\n\n"
                   "    def agent_stream(self, request: AgentRunRequest, handlers: AgentHandlers, cancellation: Cancellation | None = None) -> AgentStream:\n"
                   "        \"\"\"Starts an agent stream (`agent.stream.open` and the run entry point); the run starts with the first pull.\"\"\"\n"
                   "        return agent_stream_impl(self, request, handlers, cancellation, None)\n\n"
                   "    async def agent_stream_async(self, request: AgentRunRequest, handlers: AgentHandlers, cancellation: Cancellation | None = None) -> AgentStream:\n"
                   "        \"\"\"The async version of `agent_stream`.\"\"\"\n        return await offload(cancellation, agent_stream_impl, self, request, handlers)\n\n")
        out += [self.entry_open_method(c) for c in self.d["entry_classes"]]
        out.append(self.connector_open_method())
        return "".join(out).rstrip() + "\n"

    def agent_py(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        masked = [(f["name"], f["mask"], f["callback"]) for f in ah["fields"] if f.get("mask")]
        stream_resp = self.member("AgentStreamAdvanceResponse", "event")
        event_ty = self.pty(stream_resp["type"])
        e = self.d["runtime"]["agent_handlers"]["entries"]
        classes = "".join(self.entry_class_py(c) for c in self.d["entry_classes"])
        lists = [f for f in ah["fields"] if f.get("list")]
        direct = [f for f in lists if not f.get("callback")]
        if lists[: len(direct)] != direct or [f for f in lists if f.get("callback")] != lists[len(direct):] or len(lists) - len(direct) != 1:
            raise SystemExit("python emitter: the agent handler lists are the direct (name-routed) lists, then one selected list")
        primitives = " + ".join(f"[(_primitive({f['fact']!r}, item), item.handler) for item in (handlers.{f['name']})]" for f in lists)
        count = " + ".join(f"len((handlers.{f['name']}))" for f in direct)
        body = AGENT_BODY.replace("_RUN_ENTRY", json.dumps(e["run"])).replace("__CONTEXT__", context_methods("AgentStream").lstrip() + "    ").replace("__EVENT__", event_ty).replace("__PRIMITIVES__", primitives).replace("__DIRECT__", count)
        return (BANNER + "# ruff: noqa\n" + AGENT_HEAD + f"\n_MASKED = {tuple(masked)!r}\n\n" + body + classes)


AGENT_HEAD = '''"""The agent entry points (run and stream), the stream, the entry classes (fleet, HTTP server) and the persistence connector."""

from __future__ import annotations

from typing import TYPE_CHECKING, Any, Callable

from . import _ops
from ._kernel import (Cancellation, HandleCell, in_thread, layered, Session, adopt, bind, created_handle, decode, encode, open_call, open_retained, require,
                       run_call, selected_route, settle_sync, table_route)
from .errors import IshError
from .handlers import AgentHandlers, StorageCloseHandler, StorageHandler, ToolHandler
from .types import *

if TYPE_CHECKING:
    from .client import %%CLIENT%%
'''

AGENT_BODY = '''

def _primitive(kind: str, item: Any) -> dict[str, Any]:
    """The facts of one host primitive, as given: an absent descriptor or handler is sent absent and Rust decides."""
    return _present({"kind": kind, "name": getattr(item.descriptor, "name", None), "has_executor": item.handler is not None, "descriptor": item.descriptor})


def _present(members: dict[str, Any]) -> dict[str, Any]:
    """The members that are given: an unset member is absent on the wire, never null."""
    return {key: value for key, value in members.items() if value is not None}


def _primitives(handlers: AgentHandlers) -> list[tuple[dict[str, Any], ToolHandler]]:
    return __PRIMITIVES__


def _model_arguments(handlers: AgentHandlers) -> list[dict[str, Any]]:
    given = (("model_provider", handlers.model), ("draft_model_provider", handlers.draft_model))
    return [{"field": field, "host_provider": True} for field, handler in given if handler is not None]


def _host_facts(request: AgentRunRequest, handlers: AgentHandlers, primitives: list) -> dict[str, Any]:
    """The facts Rust composes the request from, all sent as they are: none given is an empty value Rust reads as none."""
    return _present({"primitives": [primitive for primitive, _ in primitives], "persistence_hooks": list(handlers.host_persistence),
                     "model_arguments": _model_arguments(handlers), "model_provider_options": request.model})


def _selected(callback: str, table: dict[str, Any], field: str, subject: str) -> dict[str, Callable]:
    return {callback: selected_route(table, field, subject)}


def _routes(handlers: AgentHandlers, order: list[str], primitives: list) -> dict[str, Callable]:
    count = __DIRECT__
    routes = {order[i]: primitives[i][1]._route() for i in range(count) if primitives[i][1] is not None}
    subagents = {order[i]: primitives[i][1] for i in range(count, len(primitives))}
    routes.update(_selected("__ish_host_subagent", subagents, "subagent_name", "subagent"))
    routes.update(_selected("__ish_host_persistence", handlers.host_persistence, "hook", "host_persistence"))
    return routes


def _given(handlers: AgentHandlers) -> list[tuple[Any, int, str]]:
    return [(getattr(handlers, attr), bit, callback) for attr, bit, callback in _MASKED if getattr(handlers, attr) is not None]


def _masked(handlers: AgentHandlers) -> tuple[dict[str, Callable], int]:
    given = _given(handlers)
    return {callback: handler._route() for handler, _, callback in given}, sum(bit for _, bit, _ in given)


def _compose(client: %%CLIENT%%, request: AgentRunRequest, handlers: AgentHandlers) -> tuple[Any, dict[str, Callable], int]:
    """Reports the handlers' facts to Rust's request composition and builds the table of handlers Rust's answer names."""
    primitives = _primitives(handlers)
    composed = client._call_value(_ops.AGENT_REQUEST_COMPOSE, {"request": request, "host": _host_facts(request, handlers, primitives)})
    routes = _routes(handlers, composed.get("primitive_order"), primitives)
    masked, mask = _masked(handlers)
    routes.update(masked)
    return composed["request"], routes, mask


def _run(client: %%CLIENT%%, request: AgentRunRequest, handlers: AgentHandlers, cancellation: Cancellation | None, loop: Any) -> AgentRunResponse:
    client._require_open()
    composed, routes, mask = _compose(client, request, handlers)
    return decode(AgentRunResponse, run_call(client, _RUN_ENTRY, composed, None, routes, cancellation, loop, mask))


def _stream(client: %%CLIENT%%, request: AgentRunRequest, handlers: AgentHandlers, cancellation: Cancellation | None, loop: Any) -> AgentStream:
    client._require_open()
    opened = client._call(_ops.AGENT_STREAM_OPEN, AgentStreamOpenRequest(), AgentStreamOpenResponse)
    composed, routes, mask = _compose(client, request, handlers)
    session = Session(routes, None, loop)
    composed["stream_handle"] = opened.stream
    session.spawn(_RUN_ENTRY, encode(composed), cancellation, 0, mask)
    stream = AgentStream.__new__(AgentStream)
    stream._client, stream._stream, stream._session, stream._ended = client, HandleCell(opened.stream, True, "", "stream"), session, False
    return stream


class AgentStream:
    """One Rust pull stream of an agent run: synchronous iteration, asynchronous iteration (`next_async`), `result` and `close`."""

    def next(self) -> __EVENT__ | None:
        """Takes the next event (`agent.stream.advance`); the first call starts the run. None at the end."""
        response = self._client._call(_ops.AGENT_STREAM_ADVANCE, AgentStreamAdvanceRequest(stream=self._stream.id()), AgentStreamAdvanceResponse, self._session)
        self._ended = response.event is None
        return response.event

    async def next_async(self) -> __EVENT__ | None:
        """The async version of `next`."""
        return await in_thread(self.next)

    def request(self, n: int) -> AgentStreamDemandResponse:
        """Adds `n` to the outstanding demand (`agent.stream.demand`)."""
        return self._client._call(_ops.AGENT_STREAM_DEMAND, AgentStreamDemandRequest(stream=self._stream.id(), n=n), AgentStreamDemandResponse)

    async def request_async(self, n: int) -> AgentStreamDemandResponse:
        """The async version of `request`."""
        return await in_thread(self.request, n)

    def result(self) -> AgentRunResponse | None:
        """Waits for the run and returns its response; None after an early stop (`agent.stream.result`)."""
        value = self._client._call_value(_ops.AGENT_STREAM_RESULT, AgentStreamResultRequest(stream=self._stream.id()), self._session).get("result")
        return None if value is None else decode(AgentRunResponse, value)

    async def result_async(self) -> AgentRunResponse | None:
        """The async version of `result`."""
        return await in_thread(self.result)

    def close(self) -> None:
        """Stops the stream early and releases it (`agent.stream.close`, `handle.close`). Idempotent."""
        try:
            if not self._stream.closed:
                self._client._call(_ops.AGENT_STREAM_CLOSE, AgentStreamCloseRequest(stream=self._stream.id()), AgentStreamCloseResponse)
        finally:
            self._stream.close()

    async def close_async(self) -> None:
        """The async version of `close`."""
        await in_thread(self.close)

    __CONTEXT__def __iter__(self) -> AgentStream:
        return self

    def __next__(self) -> __EVENT__:
        event = None if self._ended else self.next()
        if event is None:
            raise StopIteration
        return event

    def __aiter__(self) -> AgentStream:
        return self

    async def __anext__(self) -> __EVENT__:
        event = None if self._ended else await self.next_async()
        if event is None:
            raise StopAsyncIteration
        return event


def _open_entry(client: %%CLIENT%%, cls: type, entry: str, request: Any, handlers: dict[str, ToolHandler], closed: str, response_type: Any) -> Any:
    """Opens an entry class: the handlers' names are the request's, the session lives until Rust's closed notice."""
    data, session = open_call(client, entry, request, table_route(handlers), {}, (closed,))
    opened = adopt(response_type, data, session)
    return bind(cls, client, created_handle(opened), True, opened)


def _closer(handler: StorageCloseHandler | None) -> Callable[[], None] | None:
    return None if handler is None else (lambda: settle_sync(handler._route()("", None, Cancellation(), 0)))


def _open_connector(client: %%CLIENT%%, facade: type, entry: str, request: Any, storage: StorageHandler, storage_close: StorageCloseHandler | None, closed: str, response_type: Any) -> Any:
    """Opens a persistence store whose records the host stores."""
    client._require_open()
    session = Session({"__ish_storage": storage._route()}, None, None, (closed,), True)
    session.on_closed = _closer(storage_close)
    data = open_retained(entry, encode(request), session)
    return facade.attach(client, created_handle(adopt(response_type, data, session)))
'''
