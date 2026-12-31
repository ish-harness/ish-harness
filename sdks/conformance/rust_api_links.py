#!/usr/bin/env python3
"""Classify and verify the public Rust API against the described SDK API.

Every public Rust declaration (rustdoc, see rust_public_api_inventory.py) is either

* portable: it implements an entry of sdks/generator/describe/api.json (an operation, an operation group, a class, a
  type, a member, an error class or a runtime primitive).  The entry is a `link`; the link must resolve in api.json and
  the operations it stands for must be exercised by conformance (reached by all six SDKs, or, for an error, its codes
  asserted by a case); or
* rust-specific: it is native-only, with an approved `reason` (rust-public-api-rules.json "reasons"), each tied to
  crates, item kinds and, where it applies, modules.  A reason is never free text and never covers a declaration of a
  kind or crate it was not approved for.

Declarations of the generated crate `ish_harness` are linked by name: the crate is generated from api.json, so a struct,
field, method, constant or variant names the type or class it belongs to.  Declarations of the native crates are linked
by the module rules of rust-public-api-rules.json (first match wins, every declaration needs a rule).
"""

from __future__ import annotations

import json
import re
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
API_PATH = ROOT / "sdks/generator/describe/api.json"
RULES_PATH = HERE / "rust-public-api-rules.json"
HOSTS = ("python", "typescript", "go", "csharp", "java", "rust")
HARNESS_CRATE = "ish_harness"
LINK_KINDS = ("operation", "operation_group", "namespace", "class", "type", "member", "error", "runtime")
ASYNC_FORMS = re.compile(r"(_async)?$")


class LinkError(ValueError):
    """A link does not resolve in the described API."""


def _refs(node, out: set[str]) -> None:
    """Names of described types and classes a type expression mentions."""
    if isinstance(node, dict):
        if node.get("k") in ("type", "class") and isinstance(node.get("name"), str):
            out.add(node["name"])
        for key in ("of", "key", "value"):
            if isinstance(node.get(key), dict):
                _refs(node[key], out)
    elif isinstance(node, list):
        for item in node:
            _refs(item, out)


class Api:
    """Index of api.json: what each link kind resolves to."""

    def __init__(self, doc: dict):
        self.doc = doc
        self.operations = doc["operations"]
        self.types = doc["types"]
        self.classes = doc["classes"]
        self.errors = doc["errors"]
        self.runtime = doc.get("runtime", {})
        self.public_ops = {op for op, spec in self.operations.items() if not spec["internal"]}
        self.internal_ops = set(self.operations) - self.public_ops
        self.error_codes = {
            name: set(spec.get("codes", [])) for name, spec in self.errors.get("classes", {}).items()
        }
        # Errors the host SDKs raise about their own native binding (library loading, the JSON codec, the native call
        # envelope). Rust core never raises them; api.json lists them under errors.host.
        self.host_error_classes = {spec["type"] for spec in self.errors.get("host", {}).values()}
        self._class_own: dict[str, set[str]] = {}
        self._type_ops: dict[str, set[str]] | None = None
        self._type_internal: dict[str, bool] = {}

    # operations --------------------------------------------------------------------------------------------------
    def class_own_ops(self, name: str) -> set[str]:
        if name in self._class_own:
            return self._class_own[name]
        cls = self.classes[name]
        ops = {op for op, spec in self.operations.items() if (spec.get("home") or {}).get("class") == name}
        creator = cls.get("creator") or {}
        if creator.get("op"):
            ops.add(creator["op"])
        for method in cls.get("methods", []):
            if (method.get("call") or {}).get("op"):
                ops.add(method["call"]["op"])
        if cls.get("kind") == "stream":
            # the stream class is the one stream API over the Rust pull stream, e.g. "(agent.stream.*)"
            match = re.search(r"\(([a-z_.]+)\.\*\)", (self.runtime.get("streams") or {}).get("description", ""))
            if match and (self.runtime.get("streams") or {}).get("type") == name:
                ops |= {op for op in self.operations if op.startswith(match.group(1) + ".")}
        if creator.get("kind") == "borrowed":
            # a class built on a borrowed handle (SideEffect on persistence) is exercised through that handle's class
            for other, ocls in self.classes.items():
                if other != name and ocls.get("handle_kind") == creator.get("handle_kind"):
                    ops |= self.class_own_ops(other)
        self._class_own[name] = ops & self.public_ops
        return self._class_own[name]

    def class_ops(self, name: str, _seen: frozenset = frozenset()) -> set[str]:
        own = self.class_own_ops(name)
        if own:
            return own
        # A value class (Tool, Model, Subagent, ...) has no operation of its own: it is exercised through the classes
        # that take or return it.
        found: set[str] = set()
        for other, cls in self.classes.items():
            if other == name or other in _seen:
                continue
            mentioned: set[str] = set()
            _refs(cls.get("members", []), mentioned)
            for method in cls.get("methods", []):
                _refs(method.get("params", []), mentioned)
                _refs((method.get("options") or {}).get("members", []), mentioned)
                _refs(method.get("result"), mentioned)
                for param in method.get("params", []) + (method.get("options") or {}).get("members", []):
                    if param.get("item") == name:
                        mentioned.add(name)
            # a constructor that takes the open object itself (Sandbox(backend=...)) names its class with the handle
            mentioned.update(m["handle"]["class"] for m in cls.get("members", []) if m.get("handle"))
            value = cls.get("value") or {}
            if name in (value.get("variant"), value.get("descriptor")):
                mentioned.add(name)
            if name in mentioned:
                found |= self.class_ops(other, _seen | {name})
        agent = json.dumps(self.runtime.get("agent", {}))
        if f'"{name}"' in agent:
            found |= self.class_own_ops("Agent")
        return found

    def _build_type_ops(self) -> dict[str, set[str]]:
        types = self.types

        def closure(roots) -> set[str]:
            seen: set[str] = set()
            stack = [r for r in roots if r]
            while stack:
                name = stack.pop()
                if name in seen or name not in types:
                    continue
                seen.add(name)
                spec = types[name]
                out: set[str] = set()
                for field in spec.get("fields", []):
                    _refs(field.get("type"), out)
                out.update(v for v in spec.get("variants", []) if isinstance(v, str))
                stack.extend(out)
            return seen

        use: dict[str, set[str]] = {}

        def add(roots, ops):
            for name in closure(roots):
                use.setdefault(name, set()).update(ops)

        for op, spec in self.operations.items():
            if not spec["internal"]:
                add([spec["request"], spec["response"]], {op})
        entry_owner: dict[str, set[str]] = {}
        for cname, cls in self.classes.items():
            creator = cls.get("creator") or {}
            if creator.get("entry"):
                entry_owner.setdefault(creator["entry"], set()).add(cname)
            for method in cls.get("methods", []):
                call = method.get("call") or {}
                if call.get("entry"):
                    entry_owner.setdefault(call["entry"], set()).add(cname)
            roots: set[str] = set()
            _refs(cls.get("members", []), roots)
            for method in cls.get("methods", []):
                _refs(method.get("params", []), roots)
                _refs((method.get("options") or {}).get("members", []), roots)
                _refs(method.get("result"), roots)
                roots.update(x for x in (method.get("request"), method.get("response")) if x)
            value = cls.get("value") or {}
            roots.update(x for x in (value.get("request"), value.get("descriptor")) if x)
            add(roots, self.class_ops(cname))
        for key, entry in self.doc.get("entries", {}).items():
            owners = set(entry_owner.get(entry.get("c_function"), set()))
            owners |= {c for c, spec in self.classes.items() if entry.get("c_function") in json.dumps(spec)}
            ops: set[str] = set()
            for owner in owners:
                ops |= self.class_ops(owner)
            if not ops:  # an entry no class names is served by the operations of its own family (host_callback_open -> host.*)
                family = key.split("_", 1)[0] + "."
                ops = {op for op in self.public_ops if op.startswith(family)}
            if not ops:  # call_with_handlers: the handler-dispatching operations
                for spec in self.classes.values():
                    for method in spec.get("methods", []):
                        if (method.get("call") or {}).get("kind") == "handlers":
                            ops.add(method["call"]["op"])
                ops &= self.public_ops
            add([entry.get("request"), entry.get("response")], ops)
        # host callback signatures: the classes that take a function of that kind are the ones that exercise its types
        kinds = (self.runtime.get("functions") or {}).get("kinds", {})
        signature_owners: dict[str, set[str]] = {}

        def find_signatures(node, owner):
            if isinstance(node, dict):
                if isinstance(node.get("signature"), str):
                    signature_owners.setdefault(node["signature"], set()).add(owner)
                for value in node.values():
                    find_signatures(value, owner)
            elif isinstance(node, list):
                for value in node:
                    find_signatures(value, owner)

        for cname, cls in self.classes.items():
            find_signatures(cls, cname)
        for kind, spec in kinds.items():
            roots: set[str] = set()
            for param in spec.get("params", []):
                _refs(param.get("type"), roots)
            _refs(spec.get("returns"), roots)
            ops: set[str] = set()
            for owner in signature_owners.get(kind, set()):
                ops |= self.class_ops(owner)
            add(roots, ops)
        # whatever the Agent description names (descriptors, host members) is exercised through the agent classes
        agent_names: set[str] = set()
        for name in types:
            if f'"{name}"' in json.dumps(self.runtime.get("agent", {})):
                agent_names.add(name)
        add(agent_names, self.class_ops("Agent"))
        return use

    def type_ops(self, name: str) -> set[str]:
        if self._type_ops is None:
            self._type_ops = self._build_type_ops()
        return self._type_ops.get(name, set())

    def type_only_internal(self, name: str) -> bool:
        """True when only Rust-internal operations (exposed by no SDK) carry the type."""
        if name in self._type_internal:
            return self._type_internal[name]
        used = False
        for op in self.internal_ops:
            spec = self.operations[op]
            roots = {spec["request"], spec["response"]}
            stack = [r for r in roots if r]
            seen: set[str] = set()
            while stack:
                t = stack.pop()
                if t in seen or t not in self.types:
                    continue
                seen.add(t)
                out: set[str] = set()
                for field in self.types[t].get("fields", []):
                    _refs(field.get("type"), out)
                out.update(v for v in self.types[t].get("variants", []) if isinstance(v, str))
                stack.extend(out)
            if name in seen:
                used = True
                break
        result = used and not self.type_ops(name)
        self._type_internal[name] = result
        return result

    # members -----------------------------------------------------------------------------------------------------
    def type_members(self, name: str) -> set[str]:
        spec = self.types[name]
        out = set()
        for field in spec.get("fields", []):
            out.update({field.get("name"), field.get("key")})
        for value in spec.get("values", []):
            if isinstance(value, dict):
                out.update({value.get("name"), value.get("value")})
        return {m for m in out if m}

    def class_members(self, name: str) -> set[str]:
        cls = self.classes[name]
        out = {m.get("key") for m in cls.get("members", [])} | {m.get("name") for m in cls.get("members", [])}
        out |= {m.get("name") for m in cls.get("methods", [])}
        return {m for m in out if m}

    # links -------------------------------------------------------------------------------------------------------
    def resolve(self, link) -> dict:
        """The requirement of a link: {"ops": [...]} or {"codes": [...]}.  Raises LinkError when it does not resolve."""
        if not isinstance(link, dict) or set(link) != {"kind", "id"}:
            raise LinkError("a link is {kind, id}")
        kind, ident = link["kind"], link["id"]
        if kind not in LINK_KINDS or not isinstance(ident, str) or not ident:
            raise LinkError(f"malformed link {link!r}")
        if kind == "operation":
            if ident not in self.operations:
                raise LinkError(f"operation '{ident}' is not described")
            if ident in self.internal_ops:
                raise LinkError(f"operation '{ident}' is Rust-internal and exposed by no SDK")
            return {"ops": [ident]}
        if kind == "operation_group":
            ops = sorted(op for op in self.public_ops if any(op.startswith(p) for p in ident.split("|") if p))
            if not ops or any(not p for p in ident.split("|")):
                raise LinkError(f"operation group '{ident}' matches no described operation")
            return {"ops": ops}
        if kind == "namespace":
            if ident != "top":
                raise LinkError(f"namespace '{ident}' is not described")
            return {"ops": sorted(self.public_ops)}
        if kind == "class":
            if ident not in self.classes:
                raise LinkError(f"class '{ident}' is not described")
            ops = self.class_ops(ident)
            if not ops:
                raise LinkError(f"class '{ident}' reaches no operation")
            return {"ops": sorted(ops)}
        if kind == "type":
            if ident not in self.types:
                raise LinkError(f"type '{ident}' is not described")
            ops = self.type_ops(ident)
            if not ops:
                raise LinkError(f"type '{ident}' reaches no non-internal operation")
            return {"ops": sorted(ops)}
        if kind == "member":
            owner, _, member = ident.partition(".")
            if owner in self.types and member in self.type_members(owner):
                ops = self.type_ops(owner)
            elif owner in self.classes and member in self.class_members(owner):
                ops = self.class_ops(owner)
            else:
                raise LinkError(f"member '{ident}' is not described")
            if not ops:
                raise LinkError(f"member '{ident}' reaches no operation")
            return {"ops": sorted(ops)}
        if kind == "error":
            if ident == self.errors.get("base"):
                codes = set().union(*(c for n, c in self.error_codes.items() if n not in self.host_error_classes)) \
                    if self.error_codes else set()
            elif ident in self.error_codes:
                codes = self.error_codes[ident]
            else:
                raise LinkError(f"error '{ident}' is not described")
            if not codes:
                raise LinkError(f"error '{ident}' has no code")
            return {"codes": sorted(codes)}
        if kind == "runtime":
            if ident == "cancellation":
                ops = sorted(op for op in self.public_ops if self.operations[op].get("cancellable"))
            elif ident == "chunk_sink":
                kinds = (self.runtime.get("functions") or {}).get("kinds", {})
                if not any(p.get("type", {}).get("k") == "chunk_sink" for k in kinds.values() for p in k.get("params", [])):
                    raise LinkError("runtime 'chunk_sink' is not described")
                ops = sorted(self.class_ops("Agent"))
            else:
                raise LinkError(f"runtime primitive '{ident}' is not described")
            if not ops:
                raise LinkError(f"runtime '{ident}' reaches no operation")
            return {"ops": ops}
        raise LinkError(f"malformed link {link!r}")


def load_api(path: Path = API_PATH) -> Api:
    return Api(json.loads(path.read_text(encoding="utf-8")))


def load_rules(path: Path = RULES_PATH) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def case_codes(cases: dict) -> set[str]:
    """Every string a `code` / `*_code` / `*_codes` key holds inside the conformance cases (an asserted error code)."""
    out: set[str] = set()

    def walk(node, key=""):
        if isinstance(node, dict):
            for k, v in node.items():
                walk(v, k)
        elif isinstance(node, list):
            for v in node:
                walk(v, key)
        elif isinstance(node, str) and re.search(r"(^|_)codes?$", key):
            out.add(node)

    walk(cases)
    return out


def requirement_met(requirement: dict, reached_by_all: set[str], codes: set[str]) -> bool:
    if "ops" in requirement:
        return bool(requirement["ops"]) and set(requirement["ops"]) <= reached_by_all
    return bool(requirement["codes"]) and set(requirement["codes"]) <= codes


# -- classification --------------------------------------------------------------------------------------------------
def crate_source(row: dict) -> str:
    """The row's source path relative to its crate's src directory."""
    return row["source"].split("/src/", 1)[-1]


def _owner_of(row: dict) -> str | None:
    kind, name, parent = row["kind"], row.get("name"), row.get("parent")
    if kind in ("struct", "enum", "union", "trait"):
        return name
    return parent.split("::", 1)[0] if parent else None


def _error_class(api: Api, name: str) -> str | None:
    for cls in api.error_codes:
        if name in (f"{cls}Error", f"{cls}Details", cls):
            return cls
    return None


def derive_harness(row: dict, api: Api, rules: dict | None = None) -> dict:
    """The classification of a declaration of the generated Rust SDK crate, from the name it carries."""
    kind, name, parent = row["kind"], row.get("name"), row.get("parent")
    src = crate_source(row)
    portable = lambda k, i: {"classification": "portable", "link": {"kind": k, "id": i}}
    internal = {"classification": "rust-specific", "reason": "internal-operation-type"}
    if kind == "module":
        return portable("namespace", "top")
    if kind == "use":
        target = (row.get("signature") or {}).get("name")
        if target in api.classes:
            return portable("class", target)
        if target in api.types:
            return portable("type", target)
        return portable("namespace", "top")
    if src == "errors.rs":
        owner = _owner_of(row)
        cls = _error_class(api, name if kind == "variant" and parent == "Error" else owner or "")
        if cls in api.host_error_classes:
            return {"classification": "rust-specific", "reason": "host-binding-error"}
        return portable("error", cls or api.errors["base"])
    if src == "runtime.rs":
        owner = _owner_of(row)
        return portable("runtime", {"Cancellation": "cancellation", "ModelChunks": "chunk_sink"}.get(owner, ""))
    owner = _owner_of(row)
    if owner in api.types:
        if api.type_only_internal(owner):
            return internal
        if kind in ("struct_field", "assoc_const", "variant", "function"):
            probe = name.lower() if kind == "assoc_const" else name
            members = api.type_members(owner)
            if not api.type_ops(owner) and owner in (rules or {}).get("type_links", {}):
                return {"classification": "portable", "link": dict(rules["type_links"][owner])}
            if probe in members or name in members or (name or "").lstrip("_") in members:
                return portable("member", f"{owner}.{probe if probe in members else name}")
        if not api.type_ops(owner) and owner in (rules or {}).get("type_links", {}):
            return {"classification": "portable", "link": dict(rules["type_links"][owner])}
        return portable("type", owner)
    if owner in api.classes:
        if kind in ("struct_field", "function"):
            base = ASYNC_FORMS.sub("", name or "")
            if base.endswith("_with"):
                base = base[: -len("_with")]
            cls = api.classes[owner]
            if kind == "function":
                # the generated call of a described method is the operation that method invokes (blocking, _async, _with)
                for method in cls.get("methods", []):
                    op = (method.get("call") or {}).get("op")
                    if op in api.public_ops and base == method["name"]:
                        return portable("operation", op)
                creator_op = (cls.get("creator") or {}).get("op")
                if base == "new" and creator_op in api.public_ops:
                    return portable("operation", creator_op)
                if base == "close" and cls.get("close") and "handle.close" in api.public_ops:
                    return portable("operation", "handle.close")
            members = api.class_members(owner)
            for candidate in (name, base, base.removeprefix("get_")):
                if candidate in members:
                    return portable("member", f"{owner}.{candidate}")
        return portable("class", owner)
    return portable("namespace", "top")


def _rule_matches(rule: dict, row: dict) -> bool:
    if rule["crate"] != row["crate"]:
        return False
    if "kinds" in rule and row["kind"] not in rule["kinds"]:
        return False
    source = rule.get("source")
    if source is not None:
        src = crate_source(row)
        if not (src == source or (source.endswith("/") and src.startswith(source))):
            return False
    return True


def derive_native(row: dict, rules: dict) -> dict | None:
    for rule in rules["native"]:
        if _rule_matches(rule, row):
            if "reason" in rule:
                return {"classification": "rust-specific", "reason": rule["reason"]}
            return {"classification": "portable", "link": dict(rule["link"])}
    return None


def derive(row: dict, api: Api, rules: dict) -> dict | None:
    if row["crate"] == HARNESS_CRATE:
        return derive_harness(row, api, rules)
    return derive_native(row, rules)


# -- verification ----------------------------------------------------------------------------------------------------
def check_entry(row: dict, entry, api: Api, rules: dict) -> tuple[list[str], dict | None]:
    """Problems of one declaration's map entry and, for a portable one, the requirement its link stands for."""
    label = f"{row['crate']}::{row.get('parent') + '::' if row.get('parent') else ''}{row.get('name') or row['kind']} ({row['kind']}, {row['source']}:{row.get('line')})"
    if not isinstance(entry, dict):
        return [f"{label}: not classified"], None
    classification = entry.get("classification")
    problems: list[str] = []
    requirement = None
    expected = derive(row, api, rules)
    if expected is None:
        problems.append(f"{label}: no classification rule covers this declaration")
    if classification == "portable":
        extra = set(entry) - {"classification", "link"}
        if extra:
            problems.append(f"{label}: unexpected portable keys {sorted(extra)}")
        try:
            requirement = api.resolve(entry.get("link"))
        except LinkError as error:
            problems.append(f"{label}: portable link does not resolve: {error}")
        except (KeyError, TypeError) as error:  # malformed link
            problems.append(f"{label}: malformed portable link ({error!r})")
        if expected is not None and entry.get("link") != expected.get("link") and not problems:
            problems.append(f"{label}: link {entry.get('link')} is not the one this declaration implements ({expected})")
    elif classification == "rust-specific":
        extra = set(entry) - {"classification", "reason"}
        if extra:
            problems.append(f"{label}: unexpected rust-specific keys {sorted(extra)}")
        reason = entry.get("reason")
        spec = rules["reasons"].get(reason) if isinstance(reason, str) else None
        if spec is None:
            problems.append(f"{label}: rust-specific reason {reason!r} is not an approved reason")
        else:
            if row["crate"] not in spec["crates"]:
                problems.append(f"{label}: reason '{reason}' is not approved for crate {row['crate']}")
            if row["kind"] not in spec["kinds"]:
                problems.append(f"{label}: reason '{reason}' is not approved for item kind {row['kind']}")
            sources = spec.get("sources")
            if sources is not None:
                src = crate_source(row)
                if not any(src == s or (s.endswith("/") and src.startswith(s)) for s in sources):
                    problems.append(f"{label}: reason '{reason}' is not approved for module {src}")
            if reason == "host-binding-error":
                owner = _owner_of(row)
                cls = _error_class(api, row.get("name") if row["kind"] == "variant" and row.get("parent") == "Error" else owner or "")
                if cls not in api.host_error_classes:
                    problems.append(f"{label}: reason '{reason}' needs an error class api.json lists under errors.host")
            if reason == "internal-operation-type":
                owner = _owner_of(row)
                if owner not in api.types or not api.type_only_internal(owner):
                    problems.append(f"{label}: reason '{reason}' needs a type carried only by Rust-internal operations")
        if expected is not None and expected != entry and not problems:
            problems.append(f"{label}: classified {entry} but this declaration's rule gives {expected}")
    else:
        problems.append(f"{label}: classification {classification!r} is neither portable nor rust-specific")
    return problems, requirement


def check_rules(api: Api, rules: dict) -> list[str]:
    """Problems of the rules file itself: reasons, module links and type links must be well formed and resolve."""
    problems: list[str] = []
    for reason, spec in rules.get("reasons", {}).items():
        if not isinstance(spec.get("text"), str) or len(spec["text"]) < 40:
            problems.append(f"reason '{reason}' has no reviewable explanation")
        if not spec.get("crates") or not spec.get("kinds"):
            problems.append(f"reason '{reason}' must name the crates and item kinds it is approved for")
    for index, rule in enumerate(rules.get("native", [])):
        if rule["crate"] == HARNESS_CRATE:
            problems.append(f"native rule {index} names the generated crate {HARNESS_CRATE}; its declarations are linked by name")
        if ("reason" in rule) == ("link" in rule):
            problems.append(f"native rule {index} must have exactly one of reason or link")
        if "reason" in rule and rule["reason"] not in rules["reasons"]:
            problems.append(f"native rule {index} uses unapproved reason '{rule['reason']}'")
        if "link" in rule:
            try:
                api.resolve(rule["link"])
            except (LinkError, KeyError, TypeError) as error:
                problems.append(f"native rule {index} ({rule['crate']} {rule.get('source', '*')}) link does not resolve: {error}")
    for name, link in rules.get("type_links", {}).items():
        if name not in api.types:
            problems.append(f"type_links names '{name}', which is not a described type")
        elif api.type_ops(name):
            problems.append(f"type_links names '{name}', which reaches operations by itself")
        try:
            api.resolve(link)
        except (LinkError, KeyError, TypeError) as error:
            problems.append(f"type_links '{name}' does not resolve: {error}")
    return problems


def coverage_row(item: dict, entry, api: Api, rules: dict, reached_by_all: set[str], codes: set[str],
                 matrix_complete: bool) -> dict:
    """One row of conformance coverage for a Rust declaration (used by run.py).

    A portable declaration is complete only when its map entry is valid (the link resolves and is the one the
    declaration implements) and every operation, or error code, the link stands for was reached by every SDK. A
    rust-specific declaration is complete only as a reviewed native-only classification: it is never behavioral coverage.
    """
    problems, requirement = check_entry(item, entry, api, rules)
    classification = entry.get("classification") if isinstance(entry, dict) else None
    contract_ids: list[str] = []
    if classification == "portable":
        exercised = requirement is not None and requirement_met(requirement, reached_by_all, codes)
        complete = not problems and exercised and matrix_complete
        if not problems:
            contract_ids = [f"{entry['link']['kind']}:{entry['link']['id']}"]
    elif classification == "rust-specific":
        complete = not problems
    else:
        complete = False
    return {
        "id": item.get("id"), "crate": item.get("crate"), "source": item.get("source"), "name": item.get("name"),
        "classification": classification or "unmapped", "contract_ids": contract_ids, "complete": complete,
    }
