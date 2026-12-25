"""Python emitter: the one SDK description (sdks/generator/describe/api.json) rendered as the package `ish`.

Everything is generated: the public API (`types`, `errors`, the classes, `Agent` and the tool values), the operation layer the kernels and
runners reach, the runtime (codec, completion session, cancellation bridge, objects, agent runs: emit/python/*.txt) and the native-library
loader with the ctypes binding of sdks/c/include/ish.h (emit/python_native.py). No line of the SDK is hand-written. Python stdlib only; the
`typing_extensions` names the signatures use (`Unpack`) are imported under TYPE_CHECKING, so the SDK has no runtime dependency.
"""

from __future__ import annotations

import ast
import json
import re
from pathlib import Path

from python_classes import ClassesMixin
from python_types import TypesMixin
from python_util import BANNER, TAKEN, docstring, ident, snake_words

HERE = Path(__file__).resolve().parent


class Emitter(TypesMixin, ClassesMixin):
    def __init__(self, d: dict):
        self.d = d
        self.T = d["types"]
        self.ops = d["operations"]
        names = list(self.T) + [c["name"] for c in d["classes"].values() if not c.get("internal")]
        clash = sorted({n for n in names if names.count(n) > 1} | (set(names) & TAKEN))
        if clash:
            raise SystemExit(f"python emitter: names the SDK cannot take twice: {clash}")
        for t in self.T.values():
            if t["kind"] == "struct" and any(f["name"] == "extra" for f in t["fields"]) and t["open"]:
                raise SystemExit(f"python emitter: open struct {t['name']} has a member named extra")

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
                    base = f"list[{base}]" if spec.get("x-ish-list") else base
                    members.append(f"    {attr}: {base} | None = None\n")  # every member is optional: unset is absent, Rust refuses what it needs
                    keys.append(f"{json.dumps(attr)}: {json.dumps(member)}")
                blocks.append(f"\n\n@dataclass(kw_only=True)\nclass {c}Details:\n    \"\"\"The details members of an {c} error.\"\"\"\n\n{''.join(members)}")
                body = (f"    _details_type: ClassVar[type | None] = {c}Details\n"
                        f"    _details_keys: ClassVar[dict[str, str]] = {{{', '.join(keys)}}}\n"
                        "\n"
                        f"    def __init__(self, message: str, details: {c}Details) -> None:\n"
                        f"        IshError.__init__(self, message, {codes[0]!r}, self._wire_details(details))\n\n"
                        + f"    @property\n    def details(self) -> {c}Details:\n        \"\"\"The details members of this error, as Rust reads them from what it sent.\"\"\"\n        return self._typed_details()\n")
            else:
                body = f"    def __init__(self, message: str) -> None:\n        IshError.__init__(self, message, {codes[0]!r}, {{}})\n"
            blocks.append(f"\n\nclass {cls}(IshError):\n{docstring(v['doc'] or f'An {c} error.', '    ')}\n    _type: ClassVar[str] = {c!r}\n    _codes: ClassVar[tuple[str, ...]] = {codes!r}\n\n{body}")
            for code in codes:
                table.append(f"    {json.dumps(code)}: {cls},\n")
        for code, cls in e["codes"].items():
            if f"    {json.dumps(code)}: " not in "".join(table):
                raise SystemExit(f"python emitter: code {code} has no class")
        named = sorted({x["x-ish-type"] for v in e["classes"].values() for x in (v["details"] or {}).values() if x.get("x-ish-type")})
        imports = f"\nif TYPE_CHECKING:\n    from .types import {', '.join(named)}\n\n" if named else ""
        return (BANNER + "# ruff: noqa\n" + self.errors_head().replace("\nclass IshError", imports + "\nclass IshError", 1) + "".join(blocks) + "\n\n_CLASSES = {\n" + "".join(table) + "}\n"
                + self.errors_tail())

    def errors_head(self) -> str:
        return '''"""The error hierarchy generated from the Rust-owned catalogue (error-codes.json): one class per error type."""

from __future__ import annotations

import dataclasses
import json
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, ClassVar

class IshError(Exception):
    """The one base error of the SDK: Rust's message verbatim, its stable code (None when Rust sent none), its details (a JSON object, empty when none) and the host error that caused it."""

    message: str
    code: str | None
    cause: BaseException | None
    _raw_details: dict[str, Any]
    _type: ClassVar[str] = "Ish"
    _codes: ClassVar[tuple[str, ...]] = ()
    _details_type: ClassVar[type | None] = None
    _details_keys: ClassVar[dict[str, str]] = {}

    def __init__(self, message: str, code: str | None, details: dict[str, Any], cause: BaseException | None = None) -> None:
        super().__init__(message)
        self.message = message
        self.code = code
        self._raw_details = details
        self.cause = cause
        self.__cause__ = cause

    def __str__(self) -> str:
        return self.message

    @property
    def type(self) -> str:
        """The error type name from the catalogue."""
        return self._type

    @property
    def details(self) -> dict[str, Any]:
        """What Rust sent with the error: a JSON object; the classes that document their members answer a typed record (`error.details.reason`)."""
        return self._raw_details

    @classmethod
    def _from_envelope(cls, envelope: dict[str, Any], cause: BaseException | None = None) -> IshError:
        """The typed error of a validated failure envelope `{"error", "code", "details"}` (Rust's normalised answer always carries a code); the class
        is the catalogue's for that code, and a code the catalogue does not have is the catalogue's `envelope_malformed`."""
        code = envelope["code"]
        try:
            kind = _CLASSES[code]
        except KeyError:
            from ._kernel import _host_error

            raise _host_error("envelope_malformed") from None
        error: IshError = Exception.__new__(kind)
        IshError.__init__(error, envelope["error"], code, envelope["details"], cause)
        return error

    def _wire_detail(self, value: Any) -> Any:
        from ._kernel import encode

        return json.loads(encode(value))  # a struct, a list of structs or a plain value: the one encoder writes each

    def _wire_details(self, details: Any) -> dict[str, Any]:
        return {self._details_keys[name]: self._wire_detail(value) for name, value in vars(details).items() if value is not None} if details is not None else {}

    def _typed_details(self) -> Any:
        from ._kernel import typed_details

        return typed_details(self)
'''


    def errors_tail(self) -> str:
        return '''
'''

    # ---- handlers ----
    # ---- ops (the operation names the runtime uses, spelled outside the runtime) ----
    def ops_py(self) -> str:
        used = {"HOST_STATE_REQUIRE": "host.state.require", "HANDLE_CLOSE": "handle.close", "HANDLE_RELEASE": self.d["runtime"]["finalizers"]["operation"], "AGENT_REQUEST_COMPOSE": "agent.request.compose",
                "AGENT_REQUEST_LAYER": "agent.request.layer", "AGENT_STREAM_OPEN": "agent.stream.open", "AGENT_STREAM_ADVANCE": "agent.stream.advance",
                "AGENT_STREAM_DEMAND": "agent.stream.demand", "AGENT_STREAM_RESULT": "agent.stream.result", "AGENT_STREAM_CLOSE": "agent.stream.close",
                "AGENT_OPTIONS_VALIDATE": "agent.options.validate", "SESSION_EVENTS_ADVANCE": "session.events.advance"}
        missing = [v for v in used.values() if v not in self.ops]
        if missing:
            raise SystemExit(f"python emitter: the runtime uses operations the ABI does not have: {missing}")
        used["CALL"] = "ish_ffi_call"
        used["CALL_WITH_HANDLERS"] = "ish_ffi_call_with_completion_handlers"
        rows = "".join(f"{k} = {json.dumps(v)}\n" for k, v in used.items())
        rows += f"DEBUG_PLACEHOLDER = {self.d['runtime']['debug_text']['placeholder']!r}\n"
        rows += f"BLOCKING_CALL_MASK = {self.d['runtime']['session']['blocking_call_mask']}\n"
        rows += f"MAX_DEPTH = {self.d['runtime']['json_codec']['max_depth']}\n"
        # the operations this SDK calls: the ones of `Operations` and the ones a class calls itself (the calls that serve handlers)
        called = {m["op"] for m in self.d["operation_methods"]} | {me["call"]["op"] for c in self.d["classes"].values() for kind in ("methods", "internal_methods")
                                                                    for me in c[kind] if me.get("call", {}).get("op")}
        requests = {op: o["request"] for op, o in self.d["operations"].items() if op in called and o.get("request")}
        rows += "# The request type of each operation (types.py): the kernel walks a request by it before it is sent (runtime.json json_codec).\n"
        rows += "REQUESTS = {\n" + "".join(f"    {json.dumps(op)}: {json.dumps(name)},\n" for op, name in sorted(requests.items())) + "}\n"
        structs = {name: t for name, t in self.d["types"].items() if t["kind"] == "struct"}
        renamed = [(name, f["name"], f["key"]) for name, t in sorted(structs.items()) for f in t["fields"] if f.get("key") and f["name"] != f["key"]]
        rows += "# The wire key of each member a type names otherwise (types.py spells the public name): a request is walked under its wire keys.\n"
        rows += "WIRE_KEYS = {\n" + "".join(f"    ({json.dumps(name)}, {json.dumps(member)}): {json.dumps(key)},\n" for name, member, key in renamed) + "}\n"
        unset = {name: [f["key"] for f in t["fields"] if f.get("empty_unset")] for name, t in structs.items()}
        rows += "# The plain text members of each type (`empty_unset` in api.json): the empty string is not set, so the kernel never sends it.\n"
        rows += "EMPTY_UNSET = {\n" + "".join(f"    {json.dumps(name)}: {tuple(keys)!r},\n" for name, keys in sorted(unset.items()) if keys) + "}\n"
        return BANNER + '"""The operation names the runtime asks Rust for; the runtime itself is operation-agnostic."""\n\n' + rows

    # ---- the operation layer ----
    def operations_py(self) -> str:
        """`Operations`: one typed method per operation, request and answer as Rust sees them. It is not public: the generated classes, the
        kernels and the conformance runners reach operations through it, by name."""
        rows = []
        for m in self.d["operation_methods"]:
            name, op = ident(m["name"]), m["op"]
            resp = f"types.{m['response']}" if m["response"] else "Any"
            if m["cancellable"]:
                rows.append(f"    def {name}(self, request: dict[str, Any], cancellation: Cancellation | None = None) -> {resp}:\n{docstring(m['doc'] or f'Calls `{op}`.', '        ')}"
                            f"        return decode({resp}, run_operation({json.dumps(op)}, request, cancellation, None))\n\n"
                            f"    async def {name}_async(self, request: dict[str, Any], cancellation: Cancellation | None = None) -> {resp}:\n        \"\"\"The async version of `{m['name']}`.\"\"\"\n"
                            f"        return decode({resp}, await offload(cancellation, run_operation, {json.dumps(op)}, request))\n")
            else:
                rows.append(f"    def {name}(self, request: dict[str, Any]) -> {resp}:\n{docstring(m['doc'] or f'Calls `{op}`.', '        ')}"
                            f"        return decode({resp}, native_call({json.dumps(op)}, encode(request_of({json.dumps(op)}, request))))\n\n"
                            f"    async def {name}_async(self, request: dict[str, Any]) -> {resp}:\n        \"\"\"The async version of `{m['name']}`.\"\"\"\n"
                            f"        return await in_thread(self.{name}, request)\n")
        return (BANNER + "# ruff: noqa\n\"\"\"The typed operation layer: not public. One method per operation, the request a JSON object, the answer typed.\"\"\"\n\n"
                "from __future__ import annotations\n\nfrom typing import Any\n\nfrom . import types\nfrom ._kernel import Cancellation, decode, encode, in_thread, native_call, offload, request_of, run_operation\n\n\n"
                "class Operations:\n    \"\"\"The operations of the Rust core, by name.\"\"\"\n\n" + "\n".join(rows))

    # ---- the package entry ----
    def init_py(self, sources: dict[str, list[str]]) -> str:
        """The package: the top-level names (rule 15) imported by name from the module that defines them, and the two namespaces."""
        lines = [BANNER + '"""ISH Harness: the typed Python SDK over the Rust core, generated from the one SDK description."""\n\n# ruff: noqa\n\nfrom . import errors, types\n']
        for module, names in sources.items():
            lines.append(f"from .{module} import (\n" + "".join(f"    {n},\n" for n in sorted(names)) + ")\n")
        every = sorted(n for names in sources.values() for n in names) + ["errors", "types"]
        lines.append(f"\n__version__ = {json.dumps(self.d['package_version'])}\n\n__all__ = [\n")
        lines.append("".join(f"    {json.dumps(n)},\n" for n in every))
        lines.append("]\n")
        return "".join(lines)

    def top_level(self) -> dict[str, list[str]]:
        """Each top-level name under the module that defines it."""
        top = list(self.d["namespaces"]["top"])
        values = set(self.VALUE_CLASSES)
        where = {"Cancellation": "_kernel", "ModelChunks": "_kernel", **{n: "streams" for n, c in self.d["classes"].items() if c["kind"] == "stream"}}
        sources: dict[str, list[str]] = {}
        for name in top:
            module = where.get(name) or ("types" if name in self.T else "values" if name in values else "facades")
            sources.setdefault(module, []).append(name)
        return sources


def public_classes(text: str) -> list[str]:
    return [a or b for a, b in re.findall(r"^(?:class ([A-Z]\w*)|([A-Z][A-Za-z0-9]*) = )", text, flags=re.M)]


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
    """The one kernel module: native layer, cancellation token, runtime, objects and agent runs merged from their sources."""
    from python_native import native_py

    runtime = (HERE / "python" / "runtime.py.txt").read_text(encoding="utf-8")
    cancellation = (HERE / "python" / "cancellation.py.txt").read_text(encoding="utf-8")
    objects = (HERE / "python" / "objects.py.txt").read_text(encoding="utf-8")
    agent = (HERE / "python" / "agent.py.txt").read_text(encoding="utf-8")
    host = (HERE / "python" / "host.py.txt").read_text(encoding="utf-8")
    imports: dict[str, set[str]] = {}
    bodies = []
    for text in (native_py(description), cancellation, runtime, objects, agent, host):
        found, body = split_module(text)
        for module, names in found.items():
            imports.setdefault(module, set()).update(names)
        bodies.append("\n".join(body).strip("\n"))
    plain = sorted(imports.pop("", set()))
    froms = [f"from {m} import {', '.join(sorted(n))}" for m, n in sorted(imports.items())]
    header = "\n".join(plain + froms + ["", "from . import _ops", "from . import _internal as wire_internal",
                          "from ._loader import ABI_MAJOR, ABI_MINOR, ENV, EVENT, FILES, NOTIFY, _system, bundled_relative, loaded, locate",
            "from ._loader import _host_error as _loader_host_error  # the failures the SDK words itself, never by asking the library (MESSAGES)",
                          "from ._loader import load_native as _load", "from . import types as wire_types", "from .errors import IshError"])
    return BANNER + KERNEL_HEAD + "from __future__ import annotations\n\n" + header + "\n\n\n" + "\n\n\n".join(bodies) + "\n"


def _render_files(description: dict) -> dict[str, str]:
    from python_native import loader_py

    e = Emitter(description)
    modules = {
        "errors.py": with_all(e.errors_py()),
        "types.py": with_all(e.types_py()),
        "_internal.py": with_all(e.types_py(internal=True)),
        "facades.py": with_all(e.facades_py()),
        "values.py": with_all(e.values_py()),
        "streams.py": with_all(BANNER + "# ruff: noqa\n" + (HERE / "python" / "streams.py.txt").read_text(encoding="utf-8")),
    }
    return {"__init__.py": e.init_py(e.top_level()), "_ops.py": e.ops_py(), "_loader.py": loader_py(description), "_kernel.py": kernel_py(description), "_operations.py": e.operations_py(), **modules}


def render_files(description: dict) -> dict[str, str]:
    return _render_files(description)


def dispatch_py(description: dict) -> str:
    """Conformance support: the operation layer's method and the request type of an operation, called from an operation name and a JSON payload."""
    rows = "".join(f"    {json.dumps(m['op'])}: ({json.dumps(ident(m['name']))}, {json.dumps(m['request'])}),\n" for m in description["operation_methods"])
    return (BANNER + '"""Typed dispatch of the conformance runner: an operation name becomes the operation layer\'s method (`ish._operations.Operations`)."""\n\n'
            "TABLE = {\n" + rows + "}\n")
