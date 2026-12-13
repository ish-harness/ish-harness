"""TypeScript public SDK emitter: sdks/typescript/src/index.ts and the glue modules in sdks/typescript/src/glue/.

Inputs:
  * the Rust-owned specs (operation names and request/response schemas, via spec.Spec);
  * targets/typescript_spec/*.json, the TypeScript symbol map, read in file-name order (the order is the order of the
    declarations in index.ts, so the emitted .d.ts keeps its declaration order);
  * targets/typescript_templates/*.ts.tmpl, the glue modules (a `{{name}}` placeholder is a callback name Rust
    dispatches by, from host-callbacks.json: storage.op.<op>, storage.workflow.<method>, side_effect.status_lookup,
    server.<role>, server.approval_key) (host adapters that cannot live in Rust: koffi callback
    plumbing, Promise/AbortSignal bridging, the node:http and stdio adapters). Each is declared in glue.json with a purpose
    and a line budget and scanned by check_glue.py.

Spec items (each file: {"items": [...]}):
  {"decl": name, "exported": bool, "text": [lines]}       a type, interface or constant, verbatim TypeScript
  {"decl": "IshError", "errors": true}                      the typed errors of crates/ish-core/schemas/error-codes.json:
                                                            IshError, one `<Type>Error extends IshError` per error type
                                                            (the host-facing constructor (message, details, options):
                                                            its code is the type's first code; typed getters for its
                                                            details members and the callback members), and the
                                                            code -> class factory the kernel uses
  {"interface": name, "schema": "<op or entry point>.request|response[#<$defs name>]", "omit": [fields], "doc": [lines]}
                                                            an interface generated from that schema: a request in
                                                            camelCase, every field optional, and <name>Wire, its
                                                            wire field names; a response with the wire names and the
                                                            schema's required fields
  {"function": name, ...callable}                           a module function
  {"generated": "protocol_hosts"}                           McpServer, A2ARouter and ACPServer (targets/typescript_client.py)
  {"facades": true}                                          the classes of sdks/c/abi/facades.json (targets/typescript_facades.py)
  {"class": name, "head": [lines], "members": [member], "tail": [lines]}
member / callable:
  {"text": [lines]}                                         a field, or a callable whose body only marshals (verbatim)
  {"lead": [lines], "indent": n, "op": OpConst, "via": invoker, "T": type argument or null,
   "payload": [[field, expr], ...] or null, "ret": template over $, "kind": "return" | "stmt"}
                                                            an operation wrapper; the generator renders the call
payload entries: [field, expr] is sent as is; [field + "?", expr] is sent only when expr !== undefined (Rust applies the
default); ["...", expr] spreads an object expression into the payload.

Every operation a wrapper names must exist in sdks/c/abi/operations.json; every payload field must be a request field of
the operation's schema and every `$.field` projection a response field (when the schema is closed). Every `Op.X` constant
used anywhere in the emitted code (verbatim bodies and glue included) must name a manifest operation.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

import callbacks
import runner
import streams
import module_items
import sandboxes
import typescript_client
from spec import BANNER, HOST_CALLBACKS_JSON, ROOT

SPEC_DIR = Path(__file__).resolve().parent / "typescript_spec"
TEMPLATES = Path(__file__).resolve().parent / "typescript_templates"
IDENT = re.compile(r"^[A-Za-z_$][\w$]*$")
# Members of Error/IshError a details accessor must not shadow (`message` is the envelope's error text).
ERROR_MEMBERS = {"message", "name", "stack", "cause", "code", "details"}


def op_const(op: str) -> str:
    return "".join(part[:1].upper() + part[1:] for part in re.split(r"[._]", op) if part)


def reindent(text: str, pad: str) -> str:
    """Continuation lines of a spec expression are stored relative to the expression's first line."""
    first, *rest = text.split("\n")
    return "\n".join([first, *[(pad + ln) if ln.strip() else "" for ln in rest]])


class Emitter:
    def __init__(self, spec):
        self.spec = spec
        self.errors: list[str] = []
        self.consts = {op_const(op): op for op in spec.ops}

    # ---- validation -------------------------------------------------------------------------------------
    def check_wrapper(self, where: str, m: dict) -> None:
        op = self.consts.get(m["op"])
        if op is None:
            self.errors.append(f"{where}: Op.{m['op']} is not an operation of sdks/c/abi/operations.json")
            return
        schema = self.spec.schemas.get(op)
        if not schema:
            return
        req = schema.get("request_schema") or {}
        props = req.get("properties")
        if props is not None and req.get("additionalProperties") is False:
            for key, _ in m["payload"] or []:
                key = key.rstrip("?")
                if key != "..." and key not in props:
                    self.errors.append(f"{where}: {op} has no request field {key!r}")
        resp = schema.get("response_schema") or {}
        rprops = resp.get("properties")
        if rprops is not None and resp.get("additionalProperties") is False:
            for key in re.findall(r"\$\s*\.(\w+)", m["ret"]):
                if key not in rprops:
                    self.errors.append(f"{where}: {op} has no response field {key!r}")

    def host_names(self) -> dict[str, str]:
        """Callback names Rust dispatches by (crates/ish-core/schemas/host-callbacks.json), for {{placeholders}} in glue."""
        host = json.loads(HOST_CALLBACKS_JSON.read_text(encoding="utf-8"))
        storage = host["callbacks"]["storage"]
        entries = host["entry_points"]
        names = {f"storage.op.{op}": op for op in storage["dispatch"]}
        names |= {f"storage.workflow.{m}": m for m in storage["workflow_adapter_methods"]}
        (lookup,) = entries["ish_ffi_transactional_side_effect_run"]["dispatch"]["reserved_names"]
        names["side_effect.status_lookup"] = lookup
        # agent.run reserved tool names (agent_run.host_subagent, agent_run.host_persistence), the argument that selects
        # the handler, the request field that declares them, and each host persistence hook with its camelCase method name.
        for reserved, entry in host["entry_point_families"]["agent_run"]["dispatch"]["reserved_names"].items():
            key = f"agent_run.{entry['arguments']}"
            names |= {key: reserved, f"{key}.selected_by": entry["selected_by"], f"{key}.declared_in": entry["declared_in"]}
        hooks = host["callbacks"]["host_persistence"]["request_schema"]["properties"]["hook"]["enum"]
        camel = {hook: re.sub(r"_(\w)", lambda m: m.group(1).upper(), hook) for hook in hooks}
        names["agent_run.host_persistence.methods"] = ", ".join(f"{hook}: {json.dumps(camel[hook])}" for hook in hooks)
        # The agent HTTP server's handler names by adapter role (server.run, server.next, ...) and its approval result key.
        server = self.spec.server
        names |= {f"server.{role}": name for role, name in server["roles"].items()}
        names["server.approval_key"] = server["approval_key"]
        return names

    def substitute(self, where: str, text: str) -> str:
        names = self.host_names()

        def one(m: re.Match) -> str:
            if m.group(1) not in names:
                self.errors.append(f"{where}: {{{{{m.group(1)}}}}} is not a callback name in host-callbacks.json")
                return m.group(0)
            return names[m.group(1)]

        return re.sub(r"\{\{([\w.]+)\}\}", one, text)

    def check_consts(self, where: str, text: str) -> None:
        for name in re.findall(r"\bOp\.([A-Za-z0-9]+)\b", text):
            if name not in self.consts:
                self.errors.append(f"{where}: Op.{name} is not an operation of sdks/c/abi/operations.json")

    # ---- rendering --------------------------------------------------------------------------------------
    def wrapper(self, where: str, m: dict) -> str:
        self.check_wrapper(where, m)
        ind = " " * m["indent"]
        bi = ind + "  "
        targs = f"<{reindent(m['T'], bi)}>" if m.get("T") else ""
        head = f"{m['via']}{targs}(Op.{m['op']}"
        payload = m["payload"]
        if payload is None:
            call = head + ")"
        elif not payload:
            call = head + ", {})"
        else:
            rows = [head + ", {"]
            fp = bi + "  "
            for key, expr in payload:
                expr = reindent(expr, fp)
                if key == "...":
                    rows.append(f"{fp}...{expr},")
                    continue
                optional = key.endswith("?")
                key = key.rstrip("?")
                name = key if IDENT.match(key) else json.dumps(key)
                field = key if expr == key else f"{name}: {expr}"
                rows.append(f"{fp}...({expr} === undefined ? {{}} : {{ {field} }})," if optional else f"{fp}{field},")
            rows.append(f"{bi}}})")
            call = "\n".join(rows)
        ret = m["ret"]
        if ret.count("$") != 1:
            self.errors.append(f"{where}: ret template must use $ exactly once: {ret!r}")
        stmt = ret.replace("$", call)
        body = f"{bi}return {stmt};" if m["kind"] == "return" else f"{bi}{stmt};"
        return "\n".join(m["lead"]) + "\n" + body + "\n" + ind + "}"

    def member(self, where: str, m: dict) -> str:
        if "op" in m:
            return self.wrapper(where, m)
        text = "\n".join(m["text"])
        self.check_consts(where, text)
        return text

    # ---- typed errors (crates/ish-core/schemas/error-codes.json) -------------------------------------------
    @staticmethod
    def json_type(schema: dict) -> str:
        names = schema.get("type")
        names = names if isinstance(names, list) else [names] if names else []
        ts = {"string": "string", "integer": "number", "number": "number", "boolean": "boolean",
              "array": "JsonValue[]", "object": "JsonObject", "null": "null"}
        return " | ".join(ts[n] for n in names) if names and all(n in ts for n in names) else "JsonValue"

    def accessors(self, members: dict) -> list[str]:
        out = []
        for name, schema in members.items():
            # a detail named like a member of the error (its message) is the `detail_<name>` accessor in every SDK
            camel = re.sub(r"_([a-z0-9])", lambda m: m.group(1).upper(), f"detail_{name}" if name in ERROR_MEMBERS else name)
            ty = self.json_type(schema)
            doc = schema.get("description") or f"details.{name}"
            out += ["", f"  /** {doc} */",
                    f"  get {camel}(): {ty} | undefined {{ return errorDetail(this.details, {json.dumps(name)}) as {ty} | undefined; }}"]
        return out

    @staticmethod
    def code_type(codes: list[str]) -> str:
        return " | ".join(json.dumps(c) for c in codes)

    def error_classes(self) -> str:
        surface = self.spec.surface
        out = ["", "", "/** An error envelope's `code` and `details` (sdks/generator/surface/surface.json + error-codes.json) with Rust's message; `cause` is",
               " * the host error of the failed callback the envelope names (details.callback_id). Each code throws its typed",
               " * subclass; an envelope without a catalogued code throws IshError. */",
               "export class IshError extends Error {",
               "  declare code?: string;",
               "  declare details?: JsonValue;",
               "",
               "  constructor(message: string, code?: string, details?: JsonValue, cause?: unknown) {",
               "    super(message, cause === undefined ? undefined : { cause });",
               "    this.name = new.target.name;",
               "    if (code !== undefined) this.code = code;",
               "    if (details !== undefined) this.details = details;",
               "  }",
               *self.accessors(surface.callback_details),
               "}",
               "",
               "function errorDetail(details: JsonValue | undefined, name: string): JsonValue | undefined {",
               "  return details !== null && typeof details === \"object\" && !Array.isArray(details) ? details[name] : undefined;",
               "}"]
        table = []
        for rec in surface.error_records:
            cls = rec.native_name("typescript")
            first = json.dumps(rec.codes[0])
            table += [f"  {json.dumps(code)}: {cls}," for code in rec.codes]
            out += ["", "", f"/** The typed error of {', '.join(rec.codes)} (error-codes.json). */",
                    f"export class {cls} extends IshError {{",
                    f"  declare readonly code: {self.code_type(rec.codes)};",
                    "",
                    f"  /** An error of this type raised by host code (Rust reads its code, {first}, and details). */",
                    "  constructor(message: string, details: JsonObject = {}, cause?: unknown) {",
                    f"    super(message, {first}, details, cause);",
                    "  }",
                    *self.accessors(rec.details), "}"]
        out += ["", "", "/** The typed error class of each code of crates/ish-core/schemas/error-codes.json. */",
                "const ERROR_TYPES: Record<string, new (message: string, details: JsonObject, cause?: unknown) => IshError> = {",
                *table, "};",
                "",
                "/** The exception of a failed envelope: the typed error of its code with Rust's message, code and details (IshError",
                " * without a catalogued code); `cause` is the host error the envelope names. */",
                "function ishError(failure: { error?: string | undefined; code?: string | undefined; details?: unknown }, cause: unknown): Error {",
                "  const type = failure.code === undefined ? undefined : ERROR_TYPES[failure.code];",
                "  const details = failure.details as JsonValue | undefined;",
                "  if (!type) return new IshError(failure.error as string, failure.code, details, cause);",
                "  const object = details !== null && typeof details === \"object\" && !Array.isArray(details) ? details : {};",
                "  return Object.assign(new type(failure.error as string, object, cause), { code: failure.code });",
                "}",
                "install({ errors: ishError, base: IshError, parse: parseJson, stringify: stringifyJson });"]
        return "\n".join(out)

    # ---- interfaces generated from a request or response schema ---------------------------------------------
    def schema_of(self, where: str, source: str) -> dict:
        """`<operation>.request|response` (operation-schemas.json) or `<entry point>.request|response` (host-callbacks.json),
        optionally `#<name>`: that schema's `$defs` member."""
        source, _, definition = source.partition("#")
        name, part = source.rsplit(".", 1)
        doc = self.spec.schemas.get(name) or self.spec.host["entry_points"].get(name)
        schema = (doc or {}).get(f"{part}_schema")
        if definition:
            schema = (schema or {}).get("$defs", {}).get(definition)
        if not schema or "properties" not in schema:
            self.errors.append(f"{where}: {source} names no request or response schema with properties")
            return {"properties": {}}
        return schema

    def interface(self, it: dict) -> str:
        """An interface with one field per schema property: a request in camelCase with every field optional (Rust applies
        the defaults) and `<name>Wire`, its field names on the wire (for wireKeys); a response with the wire names and its
        required fields."""
        name, schema = it["interface"], self.schema_of(it["interface"], it["schema"])
        request = it["schema"].partition("#")[0].endswith(".request")
        required = set(schema.get("required", []))
        out = ["", "", *it.get("doc", []), f"export interface {name} {{"]
        wire = {}
        for field, prop in schema["properties"].items():
            if field in it.get("omit", []):
                continue
            key = re.sub(r"_([a-z0-9])", lambda m: m.group(1).upper(), field) if request else field
            ty = json.dumps(prop["const"]) if "const" in prop else self.json_type(prop)
            if prop.get("description"):
                out.append(f"  /** {prop['description']} */")
            out.append(f"  {key}{'' if field in required and not request else '?'}: {ty};")
            wire[key] = field
        out.append("}")
        if request:
            out += ["", f"const {name}Wire: Readonly<Record<string, string>> = {json.dumps(wire, separators=(', ', ': '))};"]
        return "\n".join(out)

    def item(self, it: dict) -> str:
        if it.get("errors"):
            return self.error_classes()
        if "interface" in it:
            return self.interface(it)
        if it.get("generated") == "functions":  # targets/typescript_client.py
            return typescript_client.render_functions(self.spec)
        if it.get("generated") == "host_handlers":  # targets/callbacks.py
            return callbacks.typescript_host_handlers()
        if it.get("generated") == "model_types":  # targets/callbacks.py
            return callbacks.typescript_model_types()
        if it.get("generated") == "sandboxes":  # targets/sandboxes.py
            return sandboxes.typescript(self.spec)
        if it.get("generated") == "streams":  # targets/streams.py
            return streams.typescript(self.spec)
        if it.get("generated") == "module_items":  # targets/module_items.py
            return module_items.typescript(self.spec)
        if it.get("generated") == "runner":  # targets/runner.py
            return runner.typescript(self.spec)
        if it.get("generated") == "protocol_hosts":  # targets/typescript_client.py
            return typescript_client.render_hosts(self.spec)
        if it.get("facades"):  # the classes of sdks/c/abi/facades.json (targets/typescript_facades.py)
            import typescript_facades  # noqa: PLC0415

            return typescript_facades.render(self.spec)
        if "class" in it:
            parts = ["\n".join(it["head"])]
            for m in it["members"]:
                parts.append(self.member(f"{it['class']}", m))
            if it["class"] == "IshClient":  # the typed operation methods (targets/typescript_client.py)
                parts.append(typescript_client.client_members(self.spec))
            parts.append("\n".join(it["tail"]))
            return "".join(parts)
        if "function" in it:
            return self.member(it["function"], it)
        text = "\n".join(it["text"])
        self.check_consts(it.get("decl") or "declaration", text)
        return text

    def render(self) -> dict[str, str]:
        files = sorted(SPEC_DIR.glob("*.json"))
        header = json.loads((SPEC_DIR / "_module.json").read_text(encoding="utf-8"))
        parts = [BANNER, *header["header"]]
        body = []
        seen: dict[str, str] = {}
        docs = [(path, json.loads(path.read_text(encoding="utf-8"))) for path in files if not path.name.startswith("_")]
        for path, doc in docs:
            for it in doc["items"]:
                name = (it.get("class") or it.get("function") or it.get("decl") or it.get("interface")
                        or it.get("generated") or ("facades" if it.get("facades") else None))
                if name in seen:
                    self.errors.append(f"{path.name}: {name} is already declared in {seen[name]}")
                seen[name] = path.name
                body.append(self.item(it))
        text = "\n".join(parts) + "".join(body) + "\n".join(header["trailer"])
        out = {"index.ts": text, "generated/ops.ts": typescript_client.render_types(self.spec)}
        for tmpl in sorted(TEMPLATES.glob("*.ts.tmpl")):
            glue = self.substitute(tmpl.name, tmpl.read_text(encoding="utf-8"))
            self.check_consts(tmpl.name, glue)
            out[f"glue/{tmpl.name[:-len('.tmpl')]}"] = f"{BANNER}\n{glue}"
        if self.errors:
            raise SystemExit("typescript target:\n  " + "\n  ".join(self.errors))
        return out


def render(spec) -> dict[str, str]:
    return Emitter(spec).render()
