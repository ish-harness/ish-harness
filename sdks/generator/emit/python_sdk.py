"""Python emitter: the one SDK description (sdks/generator/describe/api.json) rendered as the package `ish`.

Everything is generated: the typed public API (types, errors, handlers, client, facades, agent entry points), the runtime
(codec, completion session, cancellation bridge: emit/python/runtime.py.txt, the text of the description's runtime
section) and the native-library loader with the ctypes binding of sdks/c/include/ish.h (emit/python_native.py). No line of the
SDK is hand-written. Python stdlib only.
"""

from __future__ import annotations

import ast
import json
import re
from pathlib import Path

from python_classes import ClassesMixin
from python_util import BANNER, TAKEN, comment, constant_name, context_methods, docstring, ident, one_line, pascal_words, snake_words
from client_name import client_type, resolve, resolve_text

HERE = Path(__file__).resolve().parent

PRIMITIVES = {"string": "str", "integer": "int", "number": "float", "boolean": "bool", "json": "Any"}


class Emitter(ClassesMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]
        self.ops = d["operations"]
        names = list(self.T) + list(d["facades"]) + [c["name"] for c in d["entry_classes"]]
        clash = sorted({n for n in names if names.count(n) > 1} | (set(names) & (TAKEN | {client_type(d)})))
        if clash:
            raise SystemExit(f"python emitter: names the SDK cannot take twice: {clash}")
        for t in self.T.values():
            if t["kind"] == "struct" and any(f["name"] == "extra" for f in t["fields"]) and t["open"]:
                raise SystemExit(f"python emitter: open struct {t['name']} has a member named extra")

    # ---- type expressions ----
    def pty(self, t: dict) -> str:
        k = t["k"]
        if k in PRIMITIVES:
            return PRIMITIVES[k]
        if k == "list":
            return f"list[{self.pty(t['of'])}]"
        if k == "map":
            return f"dict[str, {self.pty(t['of'])}]"
        return t["name"]

    def resp_ty(self, name: str | None) -> str:
        return name if name else "Any"

    def field_ty(self, struct: dict, f: dict) -> str:
        """Every member is optional to set: unset (None) is absent from the request, and Rust refuses a missing required member."""
        return f"{self.pty(f['type'])} | None"

    # ---- types ----
    def types_py(self) -> str:
        out = [BANNER, "# ruff: noqa\nfrom __future__ import annotations\n\nfrom dataclasses import dataclass, field\nfrom typing import Any, ClassVar\n\n\n"
               "\n"]
        kinds = {"enum": [], "union": [], "struct": []}
        for name in sorted(self.T):
            kinds[self.T[name]["kind"]].append(self.T[name])
        out += [self.enum_py(t) for t in kinds["enum"]]
        out += [self.union_py(t) for t in kinds["union"]]
        bases = {v: t["name"] for t in kinds["union"] for v in t["variants"]}
        guards = {v: g for t in kinds["union"] for v, g in t["guards"].items()}
        out += [self.struct_py(t, bases.get(t["name"]), guards.get(t["name"])) for t in kinds["struct"]]
        return "".join(out).rstrip() + "\n"

    def enum_py(self, t: dict) -> str:
        seen: set[str] = set()
        names = [(constant_name(v["name"], seen), v["value"]) for v in t["values"]]
        n = t["name"]
        # Each constant is typed as its own class, so `GraphNode(kind=NodeKind.STEP)` type-checks against the `NodeKind | None` member;
        # it is a `NodeKind` (a `str`), so it serialises to the same JSON string as the plain value.
        rows = "".join(f"    {name}: ClassVar[{n}]\n" for name, _ in names)
        values = "".join(f"{n}.{name} = {n}({json.dumps(value)})\n" for name, value in names)
        return f"\n\nclass {n}(str):\n{docstring(t['doc'] or 'An open string-backed value: any string is carried to Rust, which validates it.', '    ')}\n{rows}\n\n{values}"

    def union_py(self, t: dict) -> str:
        return f"\n\nclass {t['name']}:\n{docstring(t['doc'] or 'One of its variants.', '    ')}"

    def struct_py(self, t: dict, base: str | None, guard: dict | None = None) -> str:
        n = t["name"]
        lines = [f"\n\n@dataclass(kw_only=True)\nclass {n}{f'({base})' if base else ''}:\n", docstring(t["doc"] or f"The {n} value.", "    "), "\n"]
        for f in t["fields"]:
            ty = self.field_ty(t, f)
            name = ident(f["name"])
            key = f["key"]
            default = f' = field(default=None, metadata={{"key": {json.dumps(key)}}})' if name != key else " = None"
            lines.append(comment(f["doc"], "    ", "#: ") + f"    {name}: {ty}{default}\n")
        if t["open"] and not t.get("union_member"):
            lines.append("    #: Members this SDK version does not know, kept as given; empty when there are none.\n    extra: dict[str, Any] = field(default_factory=dict)\n")
        if not t["fields"] and not (t["open"] and not t.get("union_member")):
            lines.append("    pass\n")
        if t.get("string_shorthand"):
            f = next(x for x in t["fields"] if x["key"] == t["string_shorthand"])
            lines.append(f"\n    _SHORTHAND = {json.dumps(f['key'])}\n")
            lines.append(f"\n    @classmethod\n    def from_{f['name']}(cls, value: str) -> {n}:\n"
                         f"        \"\"\"The value naming only its `{f['key']}` (the schema's string shorthand): Rust resolves the rest.\"\"\"\n"
                         f"        return cls({ident(f['name'])}=value)\n")
        return "".join(lines)

    # ---- errors ----
    def errors_py(self) -> str:
        e = self.d["errors"]
        pytypes = {"string": "str", "integer": "int", "number": "float", "boolean": "bool", "object": "dict[str, Any]", "array": "list[Any]"}
        blocks, table = [], []
        for c, v in e["classes"].items():
            cls = f"{c}Error"
            codes = tuple(v["codes"])
            body = ""
            if v["details"]:
                members, keys, named = [], [], []
                for member, spec in v["details"].items():
                    ts = [x for x in (spec["type"] if isinstance(spec["type"], list) else [spec["type"]]) if x != "null"]
                    single = len(ts) == 1
                    attr = ident(snake_words(member))
                    if spec.get("x-ish-type"):
                        named.append(f"{json.dumps(member)}: {json.dumps(spec['x-ish-type'])}")
                    base = spec.get('x-ish-type') or (pytypes[ts[0]] if single else 'Any')
                    members.append(f"    {attr}: {base} | None = None\n")  # every member is optional: unset is absent, Rust refuses what it needs
                    keys.append(f"{json.dumps(attr)}: {json.dumps(member)}")
                blocks.append(f"\n\n@dataclass(kw_only=True)\nclass {c}Details:\n    \"\"\"The details members of an {c} error.\"\"\"\n\n{''.join(members)}")
                body = (f"    _details_type: ClassVar[type | None] = {c}Details\n"
                        f"    _details_keys: ClassVar[dict[str, str]] = {{{', '.join(keys)}}}\n"
                        "\n"
                        f"    def __init__(self, message: str, details: {c}Details | None = None) -> None:\n"
                        f"        IshError.__init__(self, message, {codes[0]!r}, self._wire_details(details))\n\n"
                        + f"    def typed_details(self) -> {c}Details | None:\n        \"\"\"The typed details Rust reads from this error's details; None when it answers none.\"\"\"\n        return self._typed_details()\n")
            else:
                body = f"    def __init__(self, message: str) -> None:\n        IshError.__init__(self, message, {codes[0]!r})\n"
            blocks.append(f"\n\nclass {cls}(IshError):\n{docstring(v['doc'] or f'An {c} error.', '    ')}\n    _type: ClassVar[str] = {c!r}\n    _codes: ClassVar[tuple[str, ...]] = {codes!r}\n\n{body}")
            for code in codes:
                table.append(f"    {json.dumps(code)}: {cls},\n")
        for code, cls in e["codes"].items():
            if f"    {json.dumps(code)}: " not in "".join(table):
                raise SystemExit(f"python emitter: code {code} has no class")
        host = "".join(f"    {json.dumps(code)}: {json.dumps(v['message'])},\n" for code, v in e["host"].items())
        return (BANNER + "# ruff: noqa\n" + self.errors_head() + "".join(blocks) + "\n\n_CLASSES = {\n" + "".join(table) + "}\n\n_HOST_MESSAGES = {\n" + host + "}\n"
                + self.errors_tail())

    def errors_head(self) -> str:
        return '''"""The error hierarchy generated from the Rust-owned catalogue (error-codes.json): one class per error type."""

from __future__ import annotations

import dataclasses
from dataclasses import dataclass
from typing import Any, ClassVar

class IshError(Exception):
    """The one base error of the SDK: Rust's message verbatim, its stable code (None when Rust sent none), its details (a JSON object, empty when none) and the host error that caused it."""

    message: str
    code: str | None
    details: dict[str, Any]
    cause: BaseException | None
    _type: ClassVar[str] = "Ish"
    _codes: ClassVar[tuple[str, ...]] = ()
    _details_type: ClassVar[type | None] = None
    _details_keys: ClassVar[dict[str, str]] = {}

    def __init__(self, message: str, code: str | None = None, details: dict[str, Any] | None = None, cause: BaseException | None = None) -> None:
        super().__init__(message)
        self.message = message
        self.code = code
        self.details = details if details is not None else {}
        self.cause = cause
        self.__cause__ = cause

    def __str__(self) -> str:
        return self.message

    @property
    def type(self) -> str:
        """The error type name from the catalogue."""
        return self._type

    @classmethod
    def _from_envelope(cls, envelope: dict[str, Any], cause: BaseException | None = None) -> IshError:
        """The typed error of a validated failure envelope `{"error", "code"?, "details"?}`; an unknown code is the base error carrying that code."""
        code = envelope.get("code")
        kind = _CLASSES.get(code, IshError)
        error = kind.__new__(kind)
        IshError.__init__(error, envelope["error"], code, envelope["details"], cause)
        return error

    def _wire_detail(self, value: Any) -> Any:
        from ._kernel import _struct_wire

        return _struct_wire(value) if dataclasses.is_dataclass(value) else value

    def _wire_details(self, details: Any) -> dict[str, Any]:
        return {self._details_keys[name]: self._wire_detail(value) for name, value in vars(details).items() if value is not None} if details is not None else {}

    def _typed_details(self) -> Any:
        from ._kernel import typed_details

        return typed_details(self)
'''


    def errors_tail(self) -> str:
        return '''

def _host_error(code: str, details: dict[str, Any] | None = None, cause: BaseException | None = None) -> IshError:
    """The error of a failure the SDK raises itself (error-codes.json host_codes): the catalogue's message with its details filled in; the host library's own text is only the cause."""
    message = _HOST_MESSAGES[code]
    if details is not None:
        for name, value in details.items():
            message = message.replace("{" + name + "}", str(value))
    return IshError._from_envelope({"error": message, "code": code, "details": {} if details is None else details}, cause)
'''

    # ---- handlers ----
    def hty(self, t: dict | None) -> str:
        if t is None:
            return "None"
        return "ModelChunks" if t["k"] == "chunk_sink" else self.pty(t)

    def handlers_py(self) -> str:
        kinds = self.d["runtime"]["handlers"]["kinds"]
        out = [BANNER, "# ruff: noqa\n", self.handlers_head()]
        for kind, h in kinds.items():
            n = pascal_words(kind) + "Handler"
            params = [(ident(p["name"]), self.hty(p["type"])) for p in h["params"]]
            sig = ", ".join([t for _, t in params] + ["Cancellation"])
            ret = self.hty(h["returns"])
            if kind == "tool":
                body = "self._function(name, args, cancel)"
            elif kind == "model":
                body = "self._function(decode(" + params[0][1] + ", args), ModelChunks._make(rid), cancel)"
            elif kind == "storage_close":
                body = "self._function(cancel)"
            elif h["params"] and h["params"][0]["type"]["k"] == "json":
                body = "self._function(args, cancel)"
            else:
                body = "self._function(decode(" + params[0][1] + ", args), cancel)"
            out.append(f'''

@dataclass(frozen=True)
class {n}:
{docstring(h["doc"], "    ")}
    _function: Callable[[{sig}], Any]
    _asynchronous: bool = False

    @classmethod
    def blocking(cls, run: Callable[[{sig}], {ret}]) -> {n}:
        """A handler that runs to completion on the calling worker."""
        return cls(run)

    @classmethod
    def asynchronous(cls, run: Callable[[{sig}], Awaitable[{ret}]]) -> {n}:
        """An asynchronous handler (usable with the async forms of the calls)."""
        return cls(run, True)

    def _route(self) -> Route:
        def route(name: str, args: Any, cancel: Cancellation, rid: int) -> Any:
            refuse_async(self._asynchronous, rid, cancel)
            return {body}

        return route
''')
        out.append(self.agent_handlers_py())
        return "".join(out)

    def handlers_head(self) -> str:
        return '''"""One handler type per host-callback kind, the handlers of an agent run and the chunk sink of a host model."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable

from ._kernel import Cancellation, Route, decode, encode, native_library, refuse_async
from .types import *


class ModelChunks:
    """Streams the chunks of a host model answer; the handler's return value is the final value."""

    _id: int

    @classmethod
    def _make(cls, request_id: int) -> ModelChunks:
        chunks = object.__new__(cls)
        chunks._id = request_id
        return chunks

    def send(self, text: str) -> None:
        """Sends one partial text of the answer."""
        native_library().ish_ffi_callback_chunk(self._id, text.encode())
'''

    def agent_handlers_py(self) -> str:
        ah = self.d["runtime"]["agent_handlers"]
        fields = []
        for f in ah["fields"]:
            kn = pascal_words(f["kind"]) + "Handler"
            if f.get("list"):
                fields.append(f"    {f['name']}: list[{f['list']}] = field(default_factory=list)\n{docstring(f['doc'], '    ')}")
            elif f.get("map"):
                fields.append(f"    {f['name']}: dict[str, {kn}] = field(default_factory=dict)\n{docstring(f['doc'], '    ')}")
            else:
                fields.append(f"    {f['name']}: {kn} | None = None\n{docstring(f['doc'], '    ')}")
        holders = "".join(f"\n\n@dataclass\nclass {f['list']}:\n    \"\"\"A host {f['fact'].replace('_', ' ')}: its descriptor and the handler that runs it.\"\"\"\n\n"
                          f"    descriptor: {f['descriptor']} | None = None\n    handler: ToolHandler | None = None\n" for f in ah["fields"] if f.get("list"))
        return holders + f"\n\n@dataclass\nclass AgentHandlers:\n{docstring(ah['description'], '    ')}\n" + "".join(fields)

    # ---- ops (the operation names the runtime uses, spelled outside the runtime) ----
    def ops_py(self) -> str:
        used = {"HOST_STATE_REQUIRE": "host.state.require", "HANDLE_CLOSE": "handle.close", "AGENT_REQUEST_COMPOSE": "agent.request.compose",
                "AGENT_REQUEST_LAYER": "agent.request.layer", "AGENT_STREAM_OPEN": "agent.stream.open", "AGENT_STREAM_ADVANCE": "agent.stream.advance",
                "AGENT_STREAM_DEMAND": "agent.stream.demand", "AGENT_STREAM_RESULT": "agent.stream.result", "AGENT_STREAM_CLOSE": "agent.stream.close"}
        missing = [v for v in used.values() if v not in self.ops]
        if missing:
            raise SystemExit(f"python emitter: the runtime uses operations the ABI does not have: {missing}")
        used["CALL"] = "ish_ffi_call"
        used["CALL_WITH_HANDLERS"] = "ish_ffi_call_with_completion_handlers"
        rows = "".join(f"{k} = {json.dumps(v)}\n" for k, v in used.items())
        rows += f"BLOCKING_CALL_MASK = {self.d['runtime']['session']['blocking_call_mask']}\n"
        return BANNER + '"""The operation names the runtime asks Rust for; the runtime itself is operation-agnostic."""\n\n' + rows

    # ---- client ----
    def call_method(self, name: str, op: str, req: str | None, resp: str | None, docs: str, cancellable: bool) -> str:
        rq, rs = req or "Any", self.resp_ty(resp)
        if cancellable:
            return (f"    def _{ident(name)}_impl(self, request: {rq}, cancellation: Cancellation | None, loop: Any) -> {rs}:\n"
                    f"        return decode({rs}, run_operation(self, {json.dumps(op)}, request, cancellation, loop))\n\n"
                    f"    def {ident(name)}(self, request: {rq}, cancellation: Cancellation | None = None) -> {rs}:\n{docstring(docs or f'Calls `{op}`.', '        ')}"
                    f"        return self._{ident(name)}_impl(request, cancellation, None)\n\n"
                    f"    async def {ident(name)}_async(self, request: {rq}, cancellation: Cancellation | None = None) -> {rs}:\n        \"\"\"The async version of `{name}`.\"\"\"\n"
                    f"        return await offload(cancellation, self._{ident(name)}_impl, request)\n\n")
        return (f"    def {ident(name)}(self, request: {rq}) -> {rs}:\n{docstring(docs or f'Calls `{op}`.', '        ')}"
                f"        return self._call({json.dumps(op)}, request, {rs})\n\n"
                f"    async def {ident(name)}_async(self, request: {rq}) -> {rs}:\n        \"\"\"The async version of `{name}`.\"\"\"\n"
                f"        return await in_thread(self.{ident(name)}, request)\n\n")

    def client_py(self) -> str:
        methods = "".join(self.call_method(m["name"], m["op"], m["request"], m["response"], m["doc"], m["cancellable"]) for m in self.d["client_methods"])
        return (BANNER + "# ruff: noqa\n" + self.client_head().replace("__CONTEXT__", context_methods("%%CLIENT%%").lstrip() + "    ") + methods.rstrip() + "\n" + self.client_agent_methods())

    def client_head(self) -> str:
        return '''"""The explicit client every class and call belongs to: one typed method per operation, blocking and async."""

from __future__ import annotations

import dataclasses
from dataclasses import dataclass
from typing import Any

from ._kernel import (Cancellation, client_close, client_is_closed, client_open, client_require_open, decode, encode, in_thread, native_call,
                       native_library, offload, run_operation)
from . import _ops
from .agent import AgentHttpServer, AgentStream, AsyncDelegationFleet, _open_connector, _open_entry
from .agent import _run as agent_run_impl
from .agent import _stream as agent_stream_impl
from .facades import PersistenceStore
from .handlers import AgentHandlers, StorageCloseHandler, StorageHandler, ToolHandler
from .types import *


@dataclass(kw_only=True)
class ClientOptions:
    """Options of `%%CLIENT%%.open`."""

    native_library: str | None = None
    """Path of the native ISH library to load."""


class %%CLIENT%%:
    """The explicit client every class and call belongs to (there is no process-global client)."""

    @classmethod
    def open(cls, options: ClientOptions) -> %%CLIENT%%:
        """Opens a client: loads the native library (the explicit path, ISH_NATIVE_LIBRARY, the bundled copy, the system loader)."""
        client = cls.__new__(cls)
        client._id = client_open(options.native_library)
        return client

    @classmethod
    async def open_async(cls, options: ClientOptions) -> %%CLIENT%%:
        """The async version of `open`."""
        return await in_thread(cls.open, options)

    def close(self) -> None:
        """Closes the client; every later call fails with Rust's `client_closed` error. Idempotent."""
        client_close(self._id)

    async def close_async(self) -> None:
        """The async version of `close`."""
        await in_thread(self.close)

    __CONTEXT__def is_closed(self) -> bool:
        """Whether `close` was called."""
        return client_is_closed(self._id)

    def abi_version(self) -> AbiVersion:
        """The ABI version of the native core."""
        self._require_open()
        encoded = native_library().ish_ffi_abi_version()
        return AbiVersion(major=encoded >> 16, minor=encoded & 0xFFFF)

    async def abi_version_async(self) -> AbiVersion:
        """The async version of `abi_version`."""
        return await in_thread(self.abi_version)

    def _require_open(self) -> None:
        client_require_open(self._id)

    def _call(self, operation: str, request: Any, response_type: Any, session: Any = None) -> Any:
        return decode(response_type, self._call_value(operation, request, session))

    def _call_value(self, operation: str, request: Any, session: Any = None) -> Any:
        self._require_open()
        return native_call(operation, encode(request), session)

'''

    def client_agent_methods(self) -> str:
        return self.agent_client_methods()

    # ---- the package entry ----
    def init_py(self, modules: dict[str, list[str]]) -> str:
        """The package: every public class of every module imported by name (no star import) and listed in `__all__`."""
        lines = [BANNER + '"""ISH Harness: the typed Python SDK over the Rust core, generated from the one SDK description."""\n\n# ruff: noqa\n']
        for module, names in modules.items():
            lines.append(f"from .{module} import (\n" + "".join(f"    {n},\n" for n in names) + ")\n")
        lines.append(f"\n__version__ = {json.dumps(self.d['package_version'])}\n\n__all__ = [\n")
        lines.append("".join(f"    {json.dumps(n)},\n" for names in modules.values() for n in names))
        lines.append("]\n")
        return "".join(lines)


def public_classes(text: str) -> list[str]:
    return re.findall(r"^class ([A-Za-z]\w*)", text, flags=re.M)


def with_all(text: str) -> str:
    """The module text with `__all__`: the public classes it defines."""
    names = public_classes(text)
    rows = "".join(f"    {json.dumps(n)},\n" for n in names)
    return text.rstrip() + f"\n\n\n__all__ = [\n{rows}]\n"


KERNEL_HEAD = ('"""The SDK kernel: the native-library loader and ctypes binding of ish.h, the cancellation token, the JSON codec, the native call,\n'
               'the completion session and the async bridge. It is operation-agnostic (the operation names it needs are spelled in `_ops.py`)\n'
               'and the only module that touches threads, the event loop or the native library; every other module calls into it."""\n\n')


def split_module(text: str) -> tuple[dict[str, set[str]], list[str]]:
    """(imports by module, body lines) of a module text: its docstring, `__future__` and import statements removed."""
    tree = ast.parse(text)
    drop, imports = set(), {}
    for node in tree.body:
        first = node is tree.body[0] and isinstance(node, ast.Expr) and isinstance(node.value, ast.Constant)
        if isinstance(node, ast.Import):
            imports.setdefault("", set()).update(f"import {a.name}" + (f" as {a.asname}" if a.asname else "") for a in node.names)
        elif isinstance(node, ast.ImportFrom):
            if node.module != "__future__" and not node.level:
                imports.setdefault(node.module, set()).update(a.name for a in node.names)
        if first or isinstance(node, (ast.Import, ast.ImportFrom)):
            drop.update(range(node.lineno - 1, node.end_lineno))
    lines = text.splitlines()
    return imports, [ln for n, ln in enumerate(lines) if n not in drop]


def kernel_py(description: dict) -> str:
    """The one kernel module: native layer, cancellation token and runtime merged from their sources."""
    from python_native import native_py

    runtime = (HERE / "python" / "runtime.py.txt").read_text(encoding="utf-8")
    cancellation = (HERE / "python" / "cancellation.py.txt").read_text(encoding="utf-8")
    imports: dict[str, set[str]] = {}
    bodies = []
    for text in (native_py(description), cancellation, runtime):
        found, body = split_module(text)
        for module, names in found.items():
            imports.setdefault(module, set()).update(names)
        bodies.append("\n".join(body).strip("\n"))
    plain = sorted(imports.pop("", set()))
    froms = [f"from {m} import {', '.join(sorted(n))}" for m, n in sorted(imports.items())]
    header = "\n".join(plain + froms + ["", "from . import _ops", "from . import types as wire_types", "from .errors import IshError, _host_error"])
    return BANNER + KERNEL_HEAD + "from __future__ import annotations\n\n" + header + "\n\n\n" + "\n\n\n".join(bodies) + "\n"


def _render_files(description: dict) -> dict[str, str]:
    e = Emitter(description)
    modules = {
        "errors.py": with_all(e.errors_py()),
        "types.py": with_all(e.types_py()),
        "handlers.py": with_all(e.handlers_py()),
        "client.py": with_all(resolve_text(description, e.client_py())),
        "facades.py": with_all(e.facades_py()),
        "agent.py": with_all(e.agent_py()),
    }
    exported = {"agent": public_classes(modules["agent.py"]), "_kernel": ["Cancellation"], "client": public_classes(modules["client.py"]),
                "errors": public_classes(modules["errors.py"]), "facades": public_classes(modules["facades.py"]),
                "handlers": public_classes(modules["handlers.py"]), "types": public_classes(modules["types.py"])}
    return {"__init__.py": e.init_py(exported), "_ops.py": e.ops_py(), "_kernel.py": kernel_py(description), **modules}


def render_files(description: dict) -> dict[str, str]:
    result = _render_files(description)
    return resolve(description, result)


def _dispatch_py(description: dict) -> str:
    """Conformance support: the typed client method and request type of an operation, called from an operation name and a JSON payload."""
    rows = "".join(f"    {json.dumps(m['op'])}: ({json.dumps(m['name'])}, {m['request'] or 'None'}),\n" for m in description["client_methods"])
    return (BANNER + '"""Typed dispatch of the conformance runner: an operation name becomes the SDK\'s typed client method and request type."""\n\n'
            "from ish.types import *\n\nTABLE = {\n" + rows + "}\n")


def dispatch_py(description: dict) -> str:
    result = _dispatch_py(description)
    return resolve_text(description, result)
