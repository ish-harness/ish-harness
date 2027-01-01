#!/usr/bin/env python3
"""Build the one language-neutral SDK description (sdks/generator/describe/api.json).

Inputs (all Rust-owned or authored once, never per language):
  sdks/c/abi/operations.json                      operation names, ABI version
  crates/ish-core/schemas/operation-schemas.json  request/response schemas, and the payload schema of each session event kind
  crates/ish-core/schemas/error-codes.json        the error catalogue
  crates/ish-core/schemas/host-callbacks.json     callback kinds, entry points, notices
  sdks/c/abi/facades.json                         handle kinds and classes (v2: which class owns which operation)
  crates/ish-core/schemas/value-types.json         host value types (named like the schemas: by title)
  sdks/conformance/operation_exposure.json         rust_internal operations (no public method)
  crates/ish-core/schemas/sdk-runtime.json       the authored runtime description
  sdks/generator/targets/native_library.py        the native-library lookup (runtime.library)

Every emitter reads api.json and nothing else. `--check` fails when the committed file differs.
"""

from __future__ import annotations

import copy
import inspect
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(HERE))
from typemodel import JSON, TypeModel, pascal, snake, type_of  # noqa: E402
from classes import ClassBuilder  # noqa: E402

sys.path.insert(0, str(HERE.parent))
from targets import native_library  # noqa: E402  (by package: the target modules csharp, go, java... never share a module name with the emitters)

OUT = HERE / "api.json"
# A generated mirror retained for tools that consume the description directly.
RUNTIME_SOURCE = ROOT / "crates/ish-core/schemas/sdk-runtime.json"
RUNTIME_MIRROR = HERE / "runtime.json"


def _has_required_member(t: dict) -> bool:
    """Whether an object has a member it cannot be made without. Its empty value is then no value that stands for "absent": the object is
    there or it is not, and one given empty reaches Rust, which refuses it."""
    return t.get("kind") == "struct" and any(f.get("required") and not f.get("nullable") for f in t.get("fields") or [])


def load(path: str):
    return json.loads((ROOT / path).read_text(encoding="utf-8"))


class ValueProjection:
    """The shared description projected into host value types, before any emitter spells them."""

    def __init__(self, description: dict):
        self.d = description
        self.offer_empty_lists()
        self.T = copy.deepcopy(self.d["types"])
        self.add_host_options()
        self.settle_agent_requests()
        self.settle_names()


    def offer_empty_lists(self) -> None:
        """An unset `Vec` or map is an empty one, so a member whose empty list Rust tells from a missing one (`empty_is_a_value`) is an `Option`."""
        self.d = d = {**self.d, "types": copy.deepcopy(self.d["types"]), "classes": copy.deepcopy(self.d["classes"])}
        members = [f for t in d["types"].values() for f in t.get("fields") or []]
        for c in d["classes"].values():
            members += c["members"] + [o for m in c["methods"] + c["internal_methods"] for o in m["options"]["members"]]
        for m in members:
            if m.get("empty_is_a_value") and m["render"] == "plain":
                m["render"], m["plain"] = "optional", False

    def settle_names(self) -> None:
        """A member whose wire key is another member's name (`subagents`: the definitions of a request that also has the host `subagents`) lives under its own name."""
        for t in self.T.values():
            fields = t.get("fields") or []
            for f in fields:
                if f.get("render") == "filled" and f.get("wire_type"):
                    f["type"] = f["wire_type"]  # the class fills it: the value holds the id
                if f.get("key") != f["name"] and any(g is not f and g["name"] == f.get("key") for g in fields):
                    f["name_wins"] = True

    def settle_agent_requests(self) -> None:
        """The request of an agent method that sends the agent's own members (`members_key`) and the handle of its functions (`host_key`): the SDK fills both, and the method's
        options that the description nests under a request member (`wire_parent`) are set flat on the request."""
        for m in self.d["classes"]["Agent"]["methods"]:
            call, t = m["call"], self.T.get(m["request"] or "")
            if t is None or call["kind"] != "self_request" or not call.get("members_key"):
                continue
            for f in t["fields"]:
                if f["key"] in (call["members_key"], call.get("host_key")):
                    f["render"] = "filled"
            for o in m["options"]["members"]:
                parent = o.get("wire_parent")
                if parent:
                    f = next(f for f in t["fields"] if f["key"] == parent)
                    if f["type"]["k"] == "type":
                        continue  # a typed options struct (SessionHttpServerOptions, AgentSessionOptions) stays the request's `options` member, as in the other SDKs
                    f.setdefault("flat", []).append(o["key"])

    def add_host_options(self) -> None:
        """A request type carries the host options of the methods that take it (cancellation, optional functions): the `_with` forms read them there."""
        for c in self.d["classes"].values():
            for m in c.get("methods", []) + c.get("internal_methods", []):
                t = self.T.get(m["request"] or "")
                if t is None:
                    continue
                for o in m["options"]["members"]:
                    # an option whose name differs from its wire member (a handle option, `persistence` for `handle`) names the request's member
                    if o["name"] != o["key"] and o.get("handle") and not any(f["name"] == o["name"] for f in t["fields"]):
                        for f in t["fields"]:
                            if f["key"] == o["key"] and f["name"] == o["key"]:
                                f["name"] = o["name"]
                for o in m["options"]["host"]:
                    if any(f["name"] == o["name"] for f in t["fields"]):
                        continue
                    host = {"kind": o["kind"], **{k: v for k, v in o.items() if k in ("signature", "handler", "reserved")}}
                    t["fields"].append({"key": o["name"], "name": o["name"], "type": {"k": "json"}, "required": False, "nullable": False,
                                        "doc": "", "plain": True, "host": host, "hidden": True})


def fn_short(fn: str) -> str:
    return fn.removeprefix("ish_ffi_")


def guard_of(types: dict, variant: dict) -> dict:
    """{member key: the values it may hold} for the required members of a union variant that hold a constant or an enum value."""
    consts = {f["key"]: [f["const"]] for f in variant["fields"] if f["required"] and "const" in f}
    if consts:
        return consts
    return {f["key"]: [v["value"] for v in types[f["type"]["name"]]["values"]]
            for f in variant["fields"] if f["required"] and f["type"]["k"] == "type" and types[f["type"]["name"]]["kind"] == "enum"}


def workspace_version() -> str:
    return re.search(r'(?m)^version\s*=\s*"([^"]+)"', (ROOT / "Cargo.toml").read_text(encoding="utf-8")).group(1)


# A public member that reaches a struct with a secret member, or any-JSON a caller writes into (whatever its name), is marked in the core's
# schema (`x-ish-secret`) or has a written reason (runtime.json debug_text reviewed_members): the next such member cannot print a key unnoticed.


def named_types(ref, found: set) -> set:
    if isinstance(ref, dict):
        found.update([ref["name"]] if ref.get("k") == "type" else [])
        for value in ref.values():
            named_types(value, found)
    return found


def any_json(ref: dict) -> bool:
    return ref.get("k") in ("json", "json_object") or (ref.get("k") in ("list", "map") and any_json(ref["of"]))


def types_with_secrets(types: dict) -> set:
    found = {name for name, t in types.items() if any(f.get("secret") for f in t.get("fields", []))}
    while True:
        more = {name for name, t in types.items() if name not in found and any(named_types(f["type"], set()) & found for f in t.get("fields", []))}
        if not more:
            return found
        found |= more


def check_secret_reach(types: dict, classes: dict, debug_text: dict) -> None:
    secret = types_with_secrets(types)
    # (owner, member, whether a caller writes it: a response's any-JSON is Rust's answer)
    members = [(name, f, t.get("direction") != "response") for name, t in types.items() if t.get("public", True) for f in t.get("fields", [])]
    members += [(name, m, True) for name, c in classes.items() if c.get("public", True) for m in c["members"]]
    open_members = {
        f"{owner}.{m['key']}"
        for owner, m, written in members
        if m.get("key") and not m.get("secret") and (named_types(m["type"], set()) & secret or (written and any_json(m["type"])))
    }
    listed = [member for names in debug_text["reviewed_members"].values() for member in names]
    unreviewed = sorted(open_members - set(listed))
    stale = sorted(member for member in set(listed) if member not in open_members or listed.count(member) > 1)
    if unreviewed or stale:
        raise SystemExit(f"debug_text: mark with x-ish-secret in the core's schema or list under a reason in reviewed_members: {unreviewed}; "
                         f"reviewed twice or not needed: {stale}")


def secret_members(types: dict, classes: dict) -> list[str]:
    """`Owner.member` for every member the core's schemas mark `x-ish-secret`, by its wire key."""
    owners = [*((n, t.get("fields", [])) for n, t in types.items() if t.get("public", True)),
              *((n, c["members"]) for n, c in classes.items() if c.get("public", True) and not c["internal"])]
    return sorted({f"{name}.{m['key']}" for name, members in owners for m in members if m.get("secret")})


def _needs_unset(member: dict) -> bool:
    """A text, boolean or number whose empty, zero or false value Rust reads apart from none is never plain. A list, map or bytes member stays
    plain: a language tells its empty value from an unset one (Go: nil), and the Rust projection makes it an `Option` (`offer_empty_lists`)."""
    return bool(member.get("empty_is_a_value")) and member["type"].get("k") in ("string", "boolean", "integer", "number")


def build() -> dict:
    manifest = load("sdks/c/abi/operations.json")
    catalog = load("crates/ish-core/schemas/operation-schemas.json")
    schemas = catalog["operations"]
    host = load("crates/ish-core/schemas/host-callbacks.json")
    errors = load("crates/ish-core/schemas/error-codes.json")
    facades = load("sdks/c/abi/facades.json")
    value_types = load("crates/ish-core/schemas/value-types.json")
    exposure = load("sdks/conformance/operation_exposure.json")
    runtime = load("crates/ish-core/schemas/sdk-runtime.json")
    surface = load("crates/ish-core/schemas/sdk-surface.json")
    description_policy = load("crates/ish-core/schemas/sdk-description.json")
    runtime["agent"].update(surface["agent_type_members"])
    runtime["library"] = native_library.describe()  # the one lookup, defined once in targets/native_library.py
    runtime["json_codec"] |= {"max_depth": catalog["json_depth"]["written"], "read_depth": catalog["json_depth"]["read"]}
    ops = manifest["operations"]
    internal = set(exposure["rust_internal"])

    M = TypeModel(surface["member_representation"])
    M.nonempty_strings = description_policy["nonempty_string_constraints"]
    M.handle_kinds = {k: {"class": v["class"]} for k, v in facades["handle_kinds"].items()}
    M.member_renames = facades["member_renames"]
    M.host_members = facades["host_members"]
    op_types: dict[str, dict] = {}
    for op in ops:
        sch = schemas[op]
        req = M.root(pascal(op) + "Request", sch["request_schema"], "request")
        res = M.root(pascal(op) + "Response", sch["response_schema"], "response")
        op_types[op] = {"request": req["name"] if req else None, "response": res["name"] if res else None,
                        "doc": sch["request_schema"].get("description", "") or sch.get("title", ""),
                        "required_order": list(sch.get("required_order", [])),
                        "any_of": [list(a["required"]) for a in sch["request_schema"].get("anyOf", []) if "required" in a],
                        "catalog_internal": sch.get("internal") is True}
    entry_types: dict[str, dict] = {}
    for fn, entry in sorted(host["entry_points"].items()):
        base = pascal(fn_short(fn))
        req = M.root(base + "Request", entry["request_schema"], "request")
        res = M.root(base + "Response", entry["response_schema"], "response")
        entry_types[fn] = {"request": req["name"] if req else None, "response": res["name"] if res else None,
                           "required_order": list(entry.get("required_order", [])), "any_of": []}
    # Entry points no SDK method is generated from: Rust alone reads their request types, to walk what a host sends.
    walked = TypeModel(surface["member_representation"])
    walked.nonempty_strings, walked.handle_kinds, walked.member_renames, walked.host_members = M.nonempty_strings, M.handle_kinds, M.member_renames, M.host_members
    walked_requests = {fn: walked.root(pascal(fn_short(fn)) + "Request", entry["request_schema"], "request")["name"]
                       for fn, entry in sorted(host["request_only_entry_points"].items())}
    # storage connector request: a union of the Storage* definitions
    storage = host["callbacks"]["storage"]["request_schema"]
    M.defs = storage.get("$defs", {})
    M.direction = "response"
    variants = [M.def_ref(v["$ref"])["name"] for v in storage["oneOf"]]
    M.types["StorageRequest"] = {"kind": "union", "name": "StorageRequest", "doc": storage.get("description", ""), "variants": variants}
    M.names.add("StorageRequest")
    for t in list(M.types.values()):
        if t["kind"] == "union":
            for v in t["variants"]:
                M.types[v]["union_member"] = True
            # What tells the variants apart, so every SDK decodes a value into the variant Rust meant: a required member holding a
            # constant (`op: "get"`) or a member of a closed value set (an enum). Variants without one are told apart by their members.
            t["guards"] = {v: guard_of(M.types, M.types[v]) for v in t["variants"]}
    for cb, name in (("host_subagent", "HostSubagentRequest"), ("fleet_subagent", "FleetSubagentRequest"), ("host_persistence", "HostPersistenceRequest")):
        M.root(name, host["callbacks"][cb]["request_schema"], "response")
    for vname, vschema in value_types["structs"].items():
        M.root(vname, vschema, "response")
    # The payload of each kind of session event. An event carries it as a JSON object; the types are public, for a caller that reads one.
    event_payloads = {kind: M.payload(pascal(kind), schema)["name"] for kind, schema in catalog["events"].items()}
    # The payload of each agent stream event that no session event of the same kind has.
    for kind, schema in catalog["stream_events"].items():
        M.payload("Stream" + pascal(kind), schema)

    if M.positional:
        raise SystemExit("type names the generator would derive from a position; name each with `title` (an inline object or string "
                         "enum), a `$defs` entry or `x-ish-name` (a payload root) in the Rust schema (crates/ish-core/schemas):\n  "
                         + "\n  ".join(M.positional))

    unknown = sorted(M.named - set(M.types))
    if unknown:
        raise SystemExit(f"x-ish-type names types the API does not have: {unknown}")

    class_names = list(facades["classes"])
    lowered: dict[str, set[str]] = {}
    for n in [*M.types, *class_names]:
        lowered.setdefault(n.lower(), set()).add(n)
    clash = {k: sorted(v) for k, v in lowered.items() if len(v) > 1}
    if clash:
        raise SystemExit(f"type names that differ only in letter case (their files collide on case-insensitive file systems): {clash}")

    # A struct is "all-optional" (every member optional, Default) only when Rust never sends it: a type a response or a host callback
    # request carries has its members required as the Rust schema declares (what Rust always sends is never unwrapped by an SDK).
    def reach(names: set[str], built: bool = False) -> set[str]:
        """The types `names` hold. `built`: only those a caller writes, without the answers a request takes back (`answer`)."""
        seen: set[str] = set()
        stack = list(names)
        while stack:
            n = stack.pop()
            if n in seen or n not in M.types:
                continue
            seen.add(n)
            t = M.types[n]
            if t["kind"] == "union":
                stack += t["variants"]
            elif t["kind"] == "struct":
                for f in t["fields"]:
                    if built and f.get("answer"):
                        continue
                    ty = f["type"]
                    while ty["k"] in ("list", "map"):
                        ty = ty["of"]
                    if ty["k"] == "type":
                        stack.append(ty["name"])
        return seen

    response_roots = {t["response"] for t in op_types.values() if t["response"]} | {t["response"] for t in entry_types.values() if t["response"]}
    rust_sent = reach(response_roots | {"HostModelRequest", "HostSubagentRequest", "FleetSubagentRequest", "HostPersistenceRequest", "LifecycleRequest", "StorageRequest",
                                   "SandboxCommand", "SandboxUpload", "SandboxDownload", "SandboxSession"} | set(event_payloads.values()))
    for n, t in M.types.items():
        if t["kind"] == "struct":
            t["all_optional"] = n not in rust_sent
    # A type the caller builds (reachable from a request) that Rust also sends (reachable from a response or a host request) is a
    # both-direction type: it follows the response rule everywhere (a member Rust may omit is optional; an explicit false/0 must survive).
    request_roots = {t["request"] for t in op_types.values() if t["request"]} | {t["request"] for t in entry_types.values() if t["request"]}
    caller_built = reach(request_roots, built=True)
    for n, t in M.types.items():
        if t["kind"] == "struct" and n in rust_sent and n in caller_built:
            t["direction"] = "both"
            for f in t["fields"]:
                f["plain"] = False

    # Unknown members (`extra`), decided from the schema alone: only an open type (additionalProperties not false) carries them.
    #  "send": a type the caller builds (request or both) -> `extra` is a member of the value and of its signature (a map of any JSON, plain: empty = none);
    #  "keep": a type only Rust sends (response) -> unknown members are kept so the value round-trips; `extra` is not a signature member and is never
    #          printed (shown only when non-empty);
    #  None:   a closed type has no `extra` in any SDK.
    for t in M.types.values():
        if t["kind"] == "struct":
            t["extra"] = None if not t.get("open") else M.representation["open_members_by_direction"][t["direction"]]

    M.types["AbiVersion"] = description_policy["abi_version_type"]
    entry_only = set(surface["entry_only_operations"]) | set(host["entry_points"]["ish_ffi_call_with_handlers"]["operations"])
    # The internal typed operation layer (what IshClient was): not public, reached by the classes, the kernels and the runners.
    operation_methods = []
    for op in ops:
        if op in internal or op in entry_only:
            continue
        t = op_types[op]
        operation_methods.append({"name": op.replace(".", "_"), "op": op, "request": t["request"], "response": t["response"], "doc": t["doc"],
                                  "required_order": t["required_order"], "any_of": t["any_of"], "internal": t["catalog_internal"],
                                  "cancellable": bool(schemas[op].get("cancellable", False))})

    kinds = facades["handle_kinds"]
    handle_kinds = {}
    for k, v in kinds.items():
        creator = v["creator"]
        c = op_types[creator] if creator else entry_types[v["creator_entry"]]
        handle_kinds[k] = {**v, "creator_request": c["request"], "creator_response": c["response"]}

    # Opaque request members (runtime.json agent.opaque_members): carried as any JSON, never as a typed struct.
    for tname, members in runtime["agent"].get("opaque_members", {}).get("members", {}).items():
        for mname in members:
            f = next(x for x in M.types[tname]["fields"] if x["name"] == mname)
            f["type"] = {"k": "json"}
            f["plain"] = True
            f["opaque"] = True
            f["nullable"] = True

    builder = ClassBuilder(facades, M, op_types, entry_types, schemas, host, runtime, internal)
    classes = builder.build()
    if builder.errors:
        raise SystemExit("classes:\n  " + "\n  ".join(builder.errors))
    home = {}
    for cname, c in classes.items():
        for lst, is_internal in (("methods", False), ("internal_methods", True)):
            for m in c.get(lst, []):
                for op in (m["call"].get("op"), m.get("durable_op")):
                    if op:
                        home.setdefault(op, {"class": cname, "method": m["name"], "internal": is_internal or c["internal"]})
        cr = c.get("creator") or {}
        if cr.get("op"):
            home.setdefault(cr["op"], {"class": cname, "method": "<constructor>", "internal": c["internal"]})
        for alt in cr.get("alternatives", []):
            if alt.get("op"):
                home.setdefault(alt["op"], {"class": cname, "method": "<constructor>", "internal": c["internal"]})
        if c.get("close") and kinds.get(c.get("handle_kind") or "", {}).get("close"):
            home.setdefault(kinds[c["handle_kind"]]["close"], {"class": cname, "method": "close", "internal": False})

    entries = {}
    for fn, e in sorted(host["entry_points"].items()):
        entries[fn_short(fn)] = {"c_function": fn, "callback": e["callback"], "request": entry_types[fn]["request"], "response": entry_types[fn]["response"],
                                 "dispatch": e.get("dispatch"), "retained_until": (e.get("callbacks_outlive_call") or {}).get("until"),
                                 "completion_entry": (e.get("completion_form") or {}).get("entry_point"),
                                 "cancellable": bool(e.get("cancellable", False)),
                                 "closed_notice": (e.get("completion_form") or {}).get("closed_notice")}

    error_classes: dict[str, dict] = {}
    # Preserve the constructor's original code when a host code becomes a Rust code.
    every_code = {**errors["host_codes"], **errors["codes"]}
    if len(every_code) != len(errors["codes"]) + len(errors["host_codes"]):
        raise SystemExit("error-codes.json: a code is in both codes and host_codes")
    for code, t in errors["host_codes"].items():
        placeholders = set(re.findall(r"\{(\w+)\}", t["message"]))
        if placeholders != set(t["required"]):
            raise SystemExit(f"host code {code}: message placeholders {sorted(placeholders)} are not exactly its required details {t['required']}")
    for t in every_code.values():
        c = error_classes.setdefault(t["type"], {"name": t["type"], "codes": [], "doc": t["description"], "details": {}})
        c["details"].update(t["details"])
        c.setdefault("_required", []).append(set(t.get("required", [])))
        stray = set(t.get("required", [])) - set(t["details"])
        if stray:
            raise SystemExit(f"error {t['type']}: required lists members that are not details members: {sorted(stray)}")
    for c in error_classes.values():
        per_code = c.pop("_required")
        c["required"] = [m for m in c["details"] if all(m in codes for codes in per_code)]
    for c in error_classes.values():
        for member, spec in c["details"].items():
            named = spec.get("x-ish-type")
            listed = re.fullmatch(r"list<(\w+)>", named or "")
            if listed:
                # an array of structs: `x-ish-type: list<ChatMessage>` becomes the struct name plus `x-ish-list`, so every emitter writes one list of that type
                named = spec["x-ish-type"] = listed.group(1)
                spec["x-ish-list"] = True
            if named is not None and (named not in M.types or M.types[named]["kind"] != "struct"):
                raise SystemExit(f"error {c['name']} details.{member}: x-ish-type {named!r} is not a struct type of the API")
    for code, t in every_code.items():
        error_classes[t["type"]]["codes"].append(code)
    for name, cls in error_classes.items():
        code = description_policy["default_error_codes"][name]
        if code not in cls["codes"]:
            raise SystemExit(f"{name}: default error code {code} is not a member of its class")
        cls["default_code"] = code
    error_out = {"base": runtime["errors"]["base"], "classes": error_classes, "codes": {c: t["type"] for c, t in every_code.items()},
                 "host": {c: {"type": t["type"], "message": t["message"], "required": t["required"]} for c, t in errors["host_codes"].items()},
                 "callback_details": errors["callback_details"]}

    # The public AgentRunRequest is the per-run options type of Agent.run/stream: the agent's members (host members typed as on Agent),
    # the per-run members and the host-side cancellation (rule 23).
    agent = classes["Agent"]
    run = next(m for m in agent["methods"] if m["name"] == "run")
    per_run = [f for f in M.types["AgentRunRequest"]["fields"] if f["key"] in facades["classes"]["Agent"]["value"]["per_run"]]  # facades.json lists them; checked against x-ish-per-run below
    M.types["AgentRunRequest"]["wire_fields"] = M.types["AgentRunRequest"]["fields"]
    M.types["AgentRunRequest"]["fields"] = [dict(m, required=False) for m in agent["members"]] + per_run + [
        {"key": None, "name": "cancellation", "type": {"k": "cancellation"}, "required": False, "nullable": False, "doc": "Cancels the run.", "plain": False,
         "host": {"kind": "cancellation"}}]
    # Rust lays the run's members over the agent's by presence (`agent.request.layer`): false, 0, an empty object and an empty list replace what the
    # agent has, so a member both have is never plain. Text and any-JSON stay as they are: "" and null are not set in every SDK (json_codec).
    own = {m["name"] for m in agent["members"]}
    runs = [me["options"]["members"] for me in agent["methods"] if me["request"] == "AgentRunRequest"]
    for f in (f for fields in [M.types["AgentRunRequest"]["fields"], *runs] for f in fields if f["name"] in own):
        if f["type"]["k"] in M.representation["layer_empty_value_kinds"]:
            f["empty_is_a_value"] = True
        elif f["type"]["k"] not in M.representation["layer_plain_kinds"]:
            f["plain"] = False
    M.types["AgentRunRequest"]["public_options_of"] = "Agent"
    # AgentStream has no class entry: the options of its `next` are the request of the pull, with the cancellation every cancellable call takes.
    M.types["AgentStreamAdvanceRequest"]["fields"].append({"key": None, "name": "cancellation", "type": {"k": "cancellation"}, "required": False, "nullable": False,
                                                           "doc": "Cancels the call: only the wait for the event.", "plain": False, "host": {"kind": "cancellation"}})

    # Appended to the schema's payload documentation: the event codes it does not name (runtime.json event_codes) and the payload types.
    codes = " ".join(f"{kind} code `{code}`: {meaning}." for kind, entries in runtime["event_codes"].items() if kind != "description" for code, meaning in entries.items())
    payload = next(f for f in M.types["CoreEvent"]["fields"] if f["name"] == "payload")
    named = ", ".join(f"{kind} {name}" for kind, name in event_payloads.items())
    payload["doc"] = f"{payload['doc']} {codes} The type of each payload: {named}."

    # How every generated SDK renders each data-type member (rules 20, 21; contract-description.md section 13):
    #  request-only types (the caller builds them): every member can be left unset, Rust refuses a missing required one; a member (required
    #    or not) is `plain` when its zero value can stand for "absent" (text, lists, maps, objects, any-JSON, enums, and numbers/bools whose
    #    schema default is the zero value) and `optional` for a number or bool whose zero is a meaningful value (no default / non-zero) and for
    #    any member Rust reads apart from an absent one when it is empty, zero or false (`x-ish-empty-is-a-value` in the schema);
    #  types Rust sends (response, both): `required` when the schema requires it and it is not nullable, else `optional`.
    for t in M.types.values():
        if t["kind"] != "struct":
            continue
        for f in t["fields"]:
            if f.get("host"):
                f["render"] = "optional"
            elif t.get("direction") == "request":
                f["render"] = "required" if f["required"] and not f["nullable"] else ("plain" if f.get("plain") and not _needs_unset(f) else "optional")
                if f["render"] == "plain" and f["type"]["k"] == "type" and _has_required_member(M.types[f["type"]["name"]]):
                    f["render"] = "optional"
            else:
                f["render"] = "required" if f["required"] and not f["nullable"] else "optional"

    # The same flag on class members, method params and method options (emitters read `render` everywhere, never decide it):
    #  class members and method option members follow the request-type rule (the caller builds them: required -> optional, plain where the
    #    zero value is the schema default); `positional` is a separate fact about the constructor/call parameter list;
    #  host functions, tools, subagents and cancellation are never required to be set at the type level: optional; only the functions a class
    #    of named functions cannot do without (SandboxBackend) are `required`;
    #  method params (the positional arguments of a call) are `required`: the call cannot be written without them.
    def member_render(m: dict) -> str:
        if m.get("host") and m.get("required") and m.get("positional") is False:
            return "required"  # a function an object cannot be made without, given by name
        if m.get("host") or m.get("handle"):
            return "optional"  # host functions and class-valued members (an optional object)
        # A schema-required, non-nullable member is always sent (empty/zero included): `required`. `plain` only for a member that may be left out.
        if m.get("required") and not m.get("nullable"):
            return "required"
        if m["type"].get("k") == "type" and _has_required_member(M.types[m["type"]["name"]]):
            return "optional"
        return "plain" if m.get("plain") and not _needs_unset(m) else "optional"  # a member whose empty, zero or false value Rust reads apart from none is never plain

    for c in classes.values():
        for m in c["members"]:
            m["render"] = member_render(m)
        for lst in ("methods", "internal_methods"):
            for me in c[lst]:
                for p in me["params"]:
                    p["render"] = "required"
                for o in me["options"]["members"]:
                    o["render"] = member_render(o)
                for o in me["options"]["host"]:
                    o["render"] = "optional"
    # `null_sent` (runtime.json json_codec): a required member of any-JSON type is always sent, and the language's null given for it is sent
    # as JSON null (Rust stores or refuses it, as its schema says); every other member given as the language's null is left out, at any depth.
    def mark_null_sent(f: dict) -> None:
        if f.get("type", {}).get("k") in M.representation["null_sent_kinds"] and f.get("render") == "required" and not f.get("host") and not f.get("handle"):
            f["null_sent"] = True

    for t in M.types.values():
        for f in t.get("fields", []) if t["kind"] == "struct" else []:
            mark_null_sent(f)
    for c in classes.values():
        for m in c["members"]:
            mark_null_sent(m)
        for lst in ("methods", "internal_methods"):
            for me in c[lst]:
                for p in [*me["params"], *me["options"]["members"]]:
                    mark_null_sent(p)

    # Handle options on request types (contract-description.md section 26): a request member that carries a handle is named after the option the
    # caller writes (`persistence`, not `handle` / `persistence_handle`) and typed as the class; its wire key stays `key` and the id it holds is the
    # class's handle (`wire_type`). Read from the methods whose request is the type, so the type, the class member and the option agree.
    for c in classes.values():
        for lst in ("methods", "internal_methods"):
            for me in c[lst]:
                req = M.types.get(me.get("request") or "")
                if not req:
                    continue
                for o in [*me["params"], *me["options"]["members"]]:
                    h = o.get("handle")
                    f = next((g for g in req["fields"] if g.get("key") == o.get("key")), None) if h else None
                    if f is not None and f.get("render") != "filled":
                        f["name"] = o["name"]
                        f.setdefault("wire_type", f["type"])
                        cls = {"k": "class", "name": h["class"]}
                        f["type"] = {"k": "list", "of": cls} if h.get("list") else cls
    # every other handle member (a creator's request: ContextCreateRequest.persistence, the agent's members typed as on Agent)
    for t in M.types.values():
        for f in t.get("fields", []) if t["kind"] == "struct" else []:
            h = f.get("handle")
            if not (h and f.get("render") != "filled" and f["type"].get("k") != "class" and f["type"] != {"k": "list", "of": {"k": "class", "name": h["class"]}}):
                continue
            f.setdefault("wire_type", f["type"])
            cls = {"k": "class", "name": h["class"]}
            f["type"] = {"k": "list", "of": cls} if h.get("list") else cls

    # The exact options member list of every method (public and internal): request - positional - carried - host - handle - fixed - filled, in
    # schema order, plus the members a class flattens. Every SDK builds its options value from this list; the options TYPE is private or unnamed
    # (what is compared is the member names, not a type name). `names` excludes the host members (cancellation, functions) which are parameters of their own.
    for c in classes.values():
        for lst in ("methods", "internal_methods"):
            for me in c[lst]:
                me["options"]["names"] = [o["name"] for o in me["options"]["members"]]

    # Carried members: a request member the method does not take (not a positional parameter, option, host member, handle or fixed value) because the
    # CLASS holds it (RemoteAgent.url, Workflow.workflow_id, AguiEvent.event_type, Model.model, ...). The class value is sent as is: the method never
    # takes it, so no SDK layers a per-call value over it. `required` is the request schema's: Rust refuses the call when the class holds no value.
    for c in classes.values():
        cm = {m["key"]: m["name"] for m in c["members"] if m.get("key")}
        for lst in ("methods", "internal_methods"):
            for me in c[lst]:
                req = M.types.get(me.get("request")) if me.get("request") else None
                carried = []
                if req and c["kind"] != "static":
                    have = {p.get("key") for p in me["params"]} | {o.get("key") for o in me["options"]["members"]} | {o.get("key") for o in me["options"]["host"]} \
                        | {me["call"].get("handle_field")} | set(me["call"].get("fixed", {}))
                    for f in req["fields"]:
                        if f["key"] in have or f.get("host") or f.get("render") == "filled" or f["key"] not in cm:
                            continue
                        carried.append({"key": f["key"], "member": cm[f["key"]], "required": bool(f["required"] and not f["nullable"])})
                me["carried"] = carried
                # Held members: a call option the class also holds (Model.messages, ...). The class's value is sent, under the call's own.
                options = me["options"]["members"] if me["call"]["kind"] == "self_request" and c["name"] != "Agent" else []
                me["held"] = [{"key": o["key"], "member": cm[o["key"]]} for o in options if o["key"] in cm]

    # The core identifies members supplied by the owning class or its registered functions.
    for name, type_ in M.types.items():
        if type_["kind"] != "struct":
            continue
        filled = description_policy["filled_members"].get(name, {})
        for field in type_["fields"]:
            if field.get("key") in filled:
                field.update(render="filled", filled=True, shown=False, filled_by=filled[field["key"]])

    # `empty_unset` (runtime.json json_codec; rules 13 and 21): a plain text member is not set while it holds the empty string, so the empty
    # string given for it is never sent, like the language's null. (Go and Rust hold such a member as a plain string whose zero value is left
    # out; the SDKs whose member can also be null leave out both.) A text member that can be sent empty is rendered optional, not plain.
    # A required member is sent as the call writes it, the empty string included (a tool's `parameters`: "" means none, and Rust decides that).
    def mark_empty_unset(f: dict) -> None:
        if f.get("type", {}).get("k") in M.representation["empty_unset_kinds"] and f.get("render") == "plain" and not f.get("host") and not f.get("handle"):  # read once every member has its final rendering
            f["empty_unset"] = True

    for t in M.types.values():
        for f in t.get("fields", []) if t["kind"] == "struct" else []:
            mark_empty_unset(f)
    for c in classes.values():
        for m in c["members"]:
            mark_empty_unset(m)
        for lst in ("methods", "internal_methods"):
            for me in c[lst]:
                for p in [*me["params"], *me["options"]["members"]]:
                    mark_empty_unset(p)
    hidden_types = set(runtime["agent"].get("internal_types", [])) | set(surface["internal_types"])
    # A type reachable from the public surface is public; a type that carries an internal type is internal itself (the design makes
    # ToolDescriptor and HostSubagentDescriptor internal: Tool/Subagent values replace them), so the request types of the internal
    # operations that take descriptors stop being public instead of exposing an internal type.
    def refs(ty, acc):
        if isinstance(ty, dict):
            if ty.get("k") == "type":
                acc.add(ty["name"])
            for v in ty.values():
                refs(v, acc)
        elif isinstance(ty, list):
            for v in ty:
                refs(v, acc)

    changed = True
    while changed:
        changed = False
        for n, t in M.types.items():
            if n in hidden_types:
                continue
            for f in t.get("fields", []):
                acc: set = set()
                refs(f["type"], acc)
                if acc & hidden_types:
                    hidden_types.add(n)
                    changed = True
                    break
    for n, t in M.types.items():
        t["public"] = n not in hidden_types
    check_secret_reach(M.types, classes, runtime["debug_text"])
    # `pairs`: a secret member that is a list of the SDK's name-value pairs. Only such a member's debug text shows names of pairs.
    name_values = {"k": "list", "of": {"k": "type", "name": "NameValue"}}
    for members in [t.get("fields", []) for t in M.types.values()] + [c.get("members", []) for c in classes.values()]:
        for f in members:
            if f.get("secret") and f["type"] == name_values:
                f["pairs"] = True
    runtime["debug_text"]["secret_members"] = secret_members(M.types, classes)

    public_classes = [n for n, c in classes.items() if not c["internal"]]
    for n, c in classes.items():
        c["top_level"] = not c["internal"]
    top = public_classes + ["Cancellation", "AgentRunResponse", "StreamEvent", "ModelConfig", "ProviderKind", "ModelChunks"]
    namespaces = {"top": top, "types": sorted(n for n, t in M.types.items() if t["public"] and n not in top), "errors": sorted(error_out["classes"])}

    for op in ops:
        h = home.get(op)
        op_types[op]["public"] = bool(h and not h["internal"])
        op_types[op]["home"] = h

    # Constructor requirements are authored in the core's SDK description.
    for name, type_ in M.types.items():
        required = description_policy["constructor_required"].get(name, [])
        for field in type_.get("fields", []):
            if field.get("key") in required:
                field["constructor_required"] = True

    description = {
        "description_version": 2,
        "package_version": workspace_version(),
        "abi": manifest["abi_version"],
        "operation_count": len(ops),
        "types": M.types,
        "operations": {op: {**op_types[op], "internal": op in internal, "catalog_internal": op_types[op]["catalog_internal"], "entry_only": op in entry_only, "cancellable": bool(schemas[op].get("cancellable", False))} for op in ops},
        "operation_methods": operation_methods,
        "handle_kinds": handle_kinds,
        "classes": classes,
        "namespaces": namespaces,
        "entries": entries,
        "walked_only": {"types": walked.types, "requests": walked_requests},
        "event_payloads": event_payloads,
        "notices": host["notices"],
        "errors": error_out,
        "runtime": runtime,
    }
    return description


def render(description: dict) -> str:
    return json.dumps(description, indent=1, sort_keys=False, ensure_ascii=False) + "\n"


FILLED_OUT = ROOT / "sdks/conformance/filled_members.json"


def filled_cases(description: dict) -> str:
    """The conformance data of "a filled member is never shown": for every type Rust answers with (response or both) that has a `filled`
    member, a sample answer (wire JSON, every member set; each filled member holds the sentinel `FILLED:<Type>.<key>`). Every SDK runner decodes
    `sample` as `type` through its public decoder and asserts that no printed, serialised or debug form of the value contains a sentinel
    (and that no `extra`-style member list names the key). Generated from api.json, so every filled member is covered."""
    types = description["types"]

    def sample(ty: dict, depth: int):
        k = ty.get("k")
        if k == "string":
            return "sample"
        if k == "integer":
            return 1
        if k == "number":
            return 1.5
        if k == "boolean":
            return True
        if k == "list":
            return [sample(ty["of"], depth)] if depth < 4 else []
        if k == "map":
            return {"key": sample(ty["of"], depth)} if depth < 4 else {}
        if k == "bytes":
            return "AA=="
        if k in ("json", "json_object"):
            return {}
        if k == "type":
            t = types[ty["name"]]
            if t["kind"] == "enum":
                return t["values"][0]["value"]
            if t["kind"] == "union":
                return sample({"k": "type", "name": t["variants"][0]}, depth + 1) if depth < 4 else None
            if depth >= 4:
                return None
            return {f["key"]: (f"FILLED:{ty['name']}.{f['key']}" if f.get("filled") else sample(f["type"], depth + 1)) for f in t["fields"] if f.get("key")}
        return None

    cases = []
    for name, t in types.items():
        if t["kind"] != "struct" or t.get("direction") not in ("response", "both"):
            continue
        keys = [f["key"] for f in t["fields"] if f.get("filled")]
        if not keys:
            continue
        cases.append({"type": name, "direction": t["direction"], "filled": keys, "sentinels": [f"FILLED:{name}.{k}" for k in keys],
                      "sample": sample({"k": "type", "name": name}, 0)})
    # cleandoc: Python 3.13 strips a docstring's indentation at compile time and older versions do not
    return json.dumps({"description": inspect.cleandoc(filled_cases.__doc__), "cases": cases}, indent=1, ensure_ascii=False) + "\n"


def main(argv: list[str]) -> int:
    runtime_text = RUNTIME_SOURCE.read_text(encoding="utf-8")
    if "--check" in argv and (not RUNTIME_MIRROR.exists() or RUNTIME_MIRROR.read_text(encoding="utf-8") != runtime_text):
        print("sdks/generator/describe/runtime.json is stale: run python3 sdks/generator/describe/build.py", file=sys.stderr)
        return 1
    text = render(build())
    filled = filled_cases(json.loads(text))
    if "--check" in argv and (not FILLED_OUT.exists() or FILLED_OUT.read_text(encoding="utf-8") != filled):
        print("sdks/conformance/filled_members.json is stale: run python3 sdks/generator/describe/build.py", file=sys.stderr)
        return 1
    if "--check" in argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print("sdks/generator/describe/api.json is stale: run python3 sdks/generator/describe/build.py", file=sys.stderr)
            return 1
        print("api.json is current")
        return 0
    RUNTIME_MIRROR.write_text(runtime_text, encoding="utf-8")
    OUT.write_text(text, encoding="utf-8")
    FILLED_OUT.write_text(filled, encoding="utf-8")
    d = json.loads(text)
    print(f"wrote {OUT.relative_to(ROOT)}: {len(d['types'])} types, {len(d['operation_methods'])} operation methods, {len(d['classes'])} classes "
          f"({sum(1 for c in d['classes'].values() if not c['internal'])} public), {len(d['namespaces']['top'])} top-level names, {len(d['errors']['classes'])} error classes")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
