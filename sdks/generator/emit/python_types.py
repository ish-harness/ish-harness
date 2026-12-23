"""Python emission of the data types (`ish.types`): enums, TypedDicts (everything a request can contain) and dataclasses (answers only).

Rule 25: nested data a caller writes is a literal, so every type a request can contain is a `TypedDict` (PEP 692 `Unpack` types
the named options of a call with the request type itself). A type that only Rust answers with is a dataclass with attribute access
(`result.content`). The split is computed here from the description's request roots: a type reachable from any request root is a
TypedDict, every other struct a dataclass. Enum values are plain strings (`Literal`) with the enum class as the constants namespace
(`ProviderKind.OPENAI_RESPONSES`). `bytes` is `bytes` (rule 27).
"""

from __future__ import annotations

import json
import keyword

from python_util import comment, constant_name, docstring, ident

FUNCTIONS = {
    "tool": "Callable[[dict[str, Any], Cancellation], Any]",
    "event": "Callable[[StreamEvent], None]",
    "lifecycle": "Callable[[LifecycleRequest], Any]",
    "model": "Callable[..., ModelResponse]",
    "policy": "Callable[[Any], Any]",
    "tool_stage": "Callable[[dict[str, Any], Cancellation], Any]",
    "storage": "Callable[[StorageRequest], Any]",
    "sandbox_execute": "Callable[[SandboxCommand], SandboxCommandResult | Awaitable[SandboxCommandResult]]",
    "sandbox_upload": "Callable[[SandboxUpload], list[SandboxFile] | None | Awaitable[list[SandboxFile] | None]]",
    "sandbox_download": "Callable[[SandboxDownload], list[SandboxFile] | Awaitable[list[SandboxFile]]]",
    "sandbox_close": "Callable[[SandboxSession], None | Awaitable[None]]",
    "storage_close": "Callable[[], None]",
}
ENUM_DOC = "The values of the string members of this name; Rust refuses any other string."
HOST_KINDS = ("function", "tools", "subagents", "cancellation", "callback")
PRIMITIVES = {"string": "str", "integer": "int", "number": "float", "boolean": "bool", "json": "Any", "json_object": "dict[str, Any]", "bytes": "bytes"}


def plain_key(key: str) -> bool:
    return key.isidentifier() and not keyword.iskeyword(key)


# The debug text of a value with secret members (runtime.json debug_text): names, never values.
REDACTED = '''import dataclasses as _dataclasses
import functools as _functools


@_functools.singledispatch
def _redacted(value: object) -> object:
    return "@@REDACTED@@"


@_redacted.register(type(None))
def _redacted_unset(value: None) -> None:
    return value


@_redacted.register
def _redacted_text(value: str) -> str:
    return value and "@@REDACTED@@"


@_redacted.register
def _redacted_names(value: dict) -> dict:
    return {key: "@@REDACTED@@" for key in value}


@_redacted.register(list)
@_redacted.register(tuple)
def _redacted_items(value: list) -> list:
    return [_redacted_item(item) for item in value]


def _redacted_item(item: object) -> object:
    # a name-value pair shows its name; any other object (a provider entry) shows its keys
    return {"name": item.get("name"), "value": "@@REDACTED@@"} if isinstance(item, dict) and "value" in item else _redacted(item)


def _redacted_member(value: object, name: str, secret: tuple[str, ...]) -> str:
    item = getattr(value, name)
    return f"{name}={(_redacted(item) if name in secret else item)!r}"


def _redacted_repr(value: object, secret: tuple[str, ...]) -> str:
    members = ", ".join(_redacted_member(value, field.name, secret) for field in _dataclasses.fields(value))
    return f"{type(value).__qualname__}({members})"


'''

OPEN = '''
class _Open:
    """The answers that keep the members this SDK version does not know (hidden: they are written back as Rust sent them)."""'''


class TypesMixin:
    # ---- classification ----
    def request_reach(self) -> set[str]:
        """The names of every type a request can contain: the request roots and everything reachable from them."""
        if not hasattr(self, "_reach"):
            seen: set[str] = set()
            todo = [n for n, t in self.T.items() if t["kind"] == "struct" and t.get("root") == "request"]

            def refs(r: dict):
                if r["k"] == "type":
                    yield r["name"]
                elif r["k"] in ("list", "map"):
                    yield from refs(r["of"])

            while todo:
                name = todo.pop()
                if name in seen:
                    continue
                seen.add(name)
                t = self.T[name]
                if t["kind"] == "struct":
                    for f in t["fields"]:
                        if not f.get("answer"):
                            todo.extend(refs(f["type"]))
                elif t["kind"] == "union":
                    todo.extend(t["variants"])
            self._reach = seen
        return self._reach

    def is_dict_type(self, name: str) -> bool:
        """A struct or union a caller writes as a literal (a TypedDict)."""
        return self.T[name]["kind"] in ("struct", "union") and name in self.request_reach() and not self.T[name].get("string_shorthand")

    # ---- type expressions ----
    def pty(self, t: dict, prefix: str = "") -> str:
        """The Python spelling of a TypeRef; `prefix` qualifies the generated types (`types.` outside the types module)."""
        k = t["k"]
        if k in PRIMITIVES:
            return PRIMITIVES[k]
        if k == "list":
            return f"list[{self.pty(t['of'], prefix)}]"
        if k == "map":
            return f"dict[str, {self.pty(t['of'], prefix)}]"
        if k == "class":
            return t["name"]
        return self.named_ty(t["name"], prefix)

    def named_ty(self, name: str, prefix: str = "") -> str:
        t = self.T[name]
        prefix = "" if self.constants_class(name) or name in self.d.get("namespaces", {}).get("top", ()) else prefix
        if t["kind"] == "enum" and self.constants_class(name):
            return f"{self.literal_alias(name)} | {prefix}{name}"
        return prefix + name

    def constants_class(self, name: str) -> bool:
        """Enums the top level exports (`ProviderKind`) are classes of constants; every other enum is a `Literal` of its strings."""
        return name in self.d.get("namespaces", {}).get("top", ())

    def literal_alias(self, name: str) -> str:
        return "Literal[" + ", ".join(json.dumps(v["value"]) for v in self.T[name]["values"]) + "]"

    def resp_ty(self, name: str | None) -> str:
        return name if name else "Any"

    # ---- the module ----
    def types_py(self, internal: bool = False) -> str:
        """`types.py`: the public types; `_internal.py` (internal=True): the types api.json marks `public: false`, never named by a public one."""
        out = ["# ruff: noqa\nfrom __future__ import annotations\n\nfrom dataclasses import dataclass, field\nfrom enum import Enum\n"
               "from typing import TYPE_CHECKING, Any, Callable, ClassVar, Literal, Required, TypedDict\n\n"
               f"if TYPE_CHECKING:\n    from ._kernel import Cancellation\n    from .facades import {self.facade_names()}\n    from .values import {self.value_names()}\n\n"
               + ("" if internal else REDACTED.replace("@@REDACTED@@", self.d["runtime"]["debug_text"]["placeholder"]) + OPEN + "\n\n\n")
               + ("from .types import *  # noqa: F403\nfrom .types import _Open, _redacted_repr  # noqa: F401\n\n\n" if internal else "\n")]
        kinds = {"enum": [], "union": [], "struct": []}
        for name in sorted(self.T):
            if (self.T[name].get("public", True) is False) == internal:
                kinds[self.T[name]["kind"]].append(self.T[name])
        out += [self.enum_py(t) for t in kinds["enum"]]
        structs = kinds["struct"]
        bases = {v: t["name"] for t in kinds["union"] if not self.is_dict_type(t["name"]) for v in t["variants"]}
        guards = {v: g for t in kinds["union"] for v, g in t["guards"].items()}
        out += [self.dict_py(t) for t in structs if self.is_dict_type(t["name"])]
        out += [self.union_py(t) for t in kinds["union"]]
        out += [self.record_py(t, bases.get(t["name"]), guards.get(t["name"])) for t in structs if not self.is_dict_type(t["name"])]
        return "".join(out).rstrip() + "\n"

    def enum_py(self, t: dict) -> str:
        n = t["name"]
        if not self.constants_class(n):
            return f"\n\n{n} = {self.literal_alias(n)}\n"
        seen: set[str] = set()
        names = [(constant_name(v["name"], seen), v["value"]) for v in t["values"]]
        # The class is the constants namespace: a member is a `str` (an open string value, as in every SDK), so it serialises as it is.
        declared = "".join(f"    {name}: ClassVar[{n}]\n" for name, _ in names)
        values = "".join(f"{n}.{name} = {n}({json.dumps(value)})\n" for name, value in names)
        return f"\n\nclass {n}(str):\n{docstring(t['doc'] or ENUM_DOC, '    ')}\n{declared}\n\n{values}"

    def union_py(self, t: dict) -> str:
        n = t["name"]
        if self.is_dict_type(n):
            return f"\n\n{n} = " + " | ".join(t["variants"]) + "\n"
        return f"\n\nclass {n}:\n{docstring(t['doc'] or 'One of its variants.', '    ')}"

    # ---- TypedDicts ----
    def member_ty(self, f: dict, prefix: str = "") -> str:
        """The public type of a member: a host function or cancellation, an object (the class), or the data type."""
        host = f.get("host") or (f if f.get("kind") in HOST_KINDS else None)
        if host:
            return self.host_ty(host)
        if f.get("handle"):
            h = f["handle"]
            return f"list[{h['class']}]" if h["list"] else h["class"]
        return self.pty(f["type"], prefix)

    def host_ty(self, h: dict) -> str:
        """A host-side member: never sent. `signature` names an entry of runtime.functions."""
        kind = h["kind"]
        if kind == "cancellation":
            return "Cancellation"
        if kind in ("tools", "subagents"):
            return f"list[{h['item']}]"
        if kind == "functions_by_name":  # the hooks by name, as the `Agent` member takes them
            return "dict[str, Callable]"
        return FUNCTIONS.get(h.get("signature"), "Callable[..., Any]")

    def typed_dict(self, name: str, doc: str, t: dict, members: list[tuple[str, str, dict]], private: bool = False) -> str:
        """One TypedDict (the class form when every key is an identifier, else the functional form)."""
        if all(plain_key(k) for k, _, _ in members):
            lines = [f"\n\nclass {name}(TypedDict, total=False):\n", docstring(doc, "    "), "\n"]
            for key, ty, f in members:
                lines.append(comment(f.get("doc", ""), "    ", "#: ") + f"    {key}: {self.required(t, f, ty)}\n")
            if not members:
                lines.append("    pass\n")
            return "".join(lines)
        rows = "".join(f"    {json.dumps(key)}: {json.dumps(self.required(t, f, ty))},\n" for key, ty, f in members)
        return f"\n\n{name} = TypedDict({json.dumps(name)}, {{\n{rows}}}, total=False)\n{name}.__doc__ = {json.dumps(' '.join(doc.split()))}\n"

    EXTRA = {"name": "extra", "key": "extra", "doc": "Members this SDK version does not know: written into the request beside the known ones.", "render": "optional"}

    def option_variants(self) -> dict[str, dict[frozenset, list[dict]]]:
        """The named options of each request type a public call takes, one TypedDict per distinct member list: exactly the call's
        `options.names` (api.json), in the order api.json lists them. Calls of one request that list different names (one takes `cases`
        positionally, the other as an option) each get their own."""
        if not hasattr(self, "_variants"):
            found: dict[str, dict[frozenset, list[dict]]] = {}
            for c in self.d["classes"].values():
                if c.get("internal"):
                    continue
                creator = c.get("creator") or {}
                if creator.get("request") and c.get("constructible", True):
                    rows = [m for m in c["members"] if not m.get("positional")]
                    found.setdefault(creator["request"], {}).setdefault(frozenset(m["name"] for m in rows), rows)
                for m in c["methods"]:
                    if m.get("request"):
                        rows = [o for o in m["options"]["members"] if o["name"] in m["options"]["names"]]
                        found.setdefault(m["request"], {}).setdefault(frozenset(m["options"]["names"]), rows)
            self._variants = found
        return self._variants

    EXTRA = {"name": "extra", "key": "extra", "doc": "Members this SDK version does not know: written into the request beside the known ones.", "render": "optional"}

    def option_members(self) -> dict[str, list[dict]]:
        """The named options of each request type a public call takes: the optional members, nothing a call of that request takes as a
        parameter (`Unpack` of a TypedDict may not repeat a parameter's name). A request several calls share holds the union of their
        options less every name any of them takes positionally."""
        if not hasattr(self, "_options"):
            options: dict[str, dict[str, dict]] = {}
            fixed: dict[str, set[str]] = {}
            for c in self.d["classes"].values():
                if c.get("internal"):
                    continue
                creator = c.get("creator") or {}
                if creator.get("request") and c.get("constructible", True):
                    rows = [m for m in c["members"] if not m.get("positional")]
                    options.setdefault(creator["request"], {}).update({m["name"]: m for m in rows})
                    fixed.setdefault(creator["request"], set()).update(m["name"] for m in c["members"] if m.get("positional"))
                for m in c["methods"]:
                    if m.get("request"):
                        options.setdefault(m["request"], {}).update({o["name"]: o for o in m["options"]["members"] if o["name"] in m["options"]["names"]})
                        fixed.setdefault(m["request"], set()).update(p["name"] for p in m["params"])
            self._options = {request: [o for name, o in rows.items() if name not in fixed[request]] for request, rows in options.items()}
        return self._options

    EXTRA = {"name": "extra", "key": "extra", "doc": "Members this SDK version does not know: written into the request beside the known ones.", "render": "optional"}

    def dict_py(self, t: dict) -> str:
        """A request type is spelled whole: every member api.json describes, and `extra` when the description says the caller may send
        unknown members (`extra: "send"`). The named options a call unpacks are the private `_<Name>Options` (`Unpack` of a TypedDict may
        not repeat a parameter's name, and may not demand what the object or the call supplies). A nested value is spelled with wire keys."""
        n = t["name"]
        root = t.get("root") == "request"
        extra = [(self.EXTRA["name"], "dict[str, Any]", self.EXTRA)] if t.get("extra") == "send" else []
        whole = [(f["name"] if root else f["key"], self.member_ty(f), f) for f in t["fields"] if not f.get("filled")] + extra
        text = self.typed_dict(n, t["doc"] or f"The {n} value.", t, whole)
        out = text
        for names, rows in (self.option_variants().get(n, {}) if root else {}).items():
            rows = [f for f in rows if not f.get("filled")]
            if rows:
                options = [(f["name"], self.member_ty(f), f) for f in rows] + extra
                out += self.typed_dict(self.options_name(n, names), f"The named options of the calls that take a {n}.", t, options, True)
        return out

    def options_name(self, request: str, names: Any) -> str:
        """The private TypedDict a call unpacks for the options `names` of `request`: `_<Request>Options` for the longest list, and
        `_<Request>Without<Members>Options` for a call that takes some of those members another way."""
        names = frozenset(names)
        widest = max(self.option_variants()[request], key=lambda v: (len(v), sorted(v)))
        missing = "".join(part.capitalize() for name in sorted(widest - names) for part in name.split("_"))
        return f"_{request}Without{missing}Options" if missing else f"_{request}Options"

    def required(self, t: dict, f: dict, ty: str) -> str:
        """The member as `render` says (api.json): `Required[...]` for `required`; a type Rust also sends spells `| None` on a member
        that may arrive as null."""
        render = f.get("render") or next((x["render"] for x in t["fields"] if x["key"] == f["key"]), "optional")
        if t.get("root") != "request" and (f.get("nullable") or render == "optional") and not ty.endswith("| None"):
            ty = f"{ty} | None"
        return f"Required[{ty}]" if render == "required" and (not f.get("host") or f.get("positional") is False) else ty

    # ---- dataclasses (answers) ----
    def record_py(self, t: dict, base: str | None, guard: dict | None = None) -> str:
        n = t["name"]
        opens = t.get("extra") == "keep"
        bases = ", ".join((["_Open"] if opens else []) + ([base] if base else []))
        lines = [f"\n\n@dataclass(kw_only=True)\nclass {n}{f'({bases})' if bases else ''}:\n", docstring(t["doc"] or f"The {n} value.", "    "), "\n"]
        ordered = sorted((f for f in t["fields"] if not f.get("filled")), key=lambda f: not f["required"])
        for f in ordered:
            ty = self.pty(f["type"])
            name, key = ident(f["name"]), f["key"]
            if f["render"] == "required":
                default = f' = field(metadata={{"key": {json.dumps(key)}}})' if name != key else ""
                lines.append(comment(f["doc"], "    ", "#: ") + f"    {name}: {ty}{default}\n")
            else:
                default = f' = field(default=None, metadata={{"key": {json.dumps(key)}}})' if name != key else " = None"
                lines.append(comment(f["doc"], "    ", "#: ") + f"    {name}: {ty} | None{default}\n")
        filled = [f["key"] for f in t["fields"] if f.get("filled")]
        secret = tuple(ident(f["name"]) for f in ordered if f.get("secret"))
        if secret:
            lines.append(f"\n    def __repr__(self) -> str:\n        return _redacted_repr(self, {secret!r})\n")
        if filled:
            lines.append(f"    #: Members the SDK reads and fills itself (handles): never shown, never kept in `extra`.\n    _filled: ClassVar[tuple[str, ...]] = {tuple(filled)!r}\n")
        sent = tuple(ident(f["name"]) for f in ordered if f.get("null_sent"))
        if sent:
            lines.append(f"    #: Required members of any JSON type: None is sent as null.\n    _null_sent: ClassVar[tuple[str, ...]] = {sent!r}\n")
        if t.get("extra") == "send":
            lines.append("    #: Members this SDK version does not know: Rust writes them into the request beside the known ones.\n    extra: dict[str, Any] | None = None\n")
        elif not t["fields"]:
            lines.append("    pass\n")
        if t.get("string_shorthand"):
            member = t["string_shorthand"]
            lines.append(f"\n    @classmethod\n    def from_{member}(cls, value: str) -> {n}:\n        \"\"\"The {n} that the string {member} stands for.\"\"\"\n        return cls({member}=value)\n")
        return "".join(lines)
