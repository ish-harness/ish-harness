"""TypeScript typed operation methods and protocol host classes, generated from the Rust-owned specs.

  generated/ops.ts       one `<Pascal>Request` / `<Pascal>Response` interface pair per operation, from
                         crates/ish-core/schemas/operation-schemas.json (re-exported by index.ts)
  IshClient members      one camelCase method per operation of sdks/c/abi/operations.json (except the rust_internal
                         operations of sdks/conformance/operation_exposure.json): it sends the request object as the
                         payload (an omitted optional field is not sent: Rust applies its default) and returns the
                         response data. An operation with a `cancellation_token` member also gets `<name>Async(request,
                         signal)`, run off the event loop with the signal mapped to that token. An operation of
                         `ish_ffi_call_with_handlers` (host-callbacks.json) returns a
                         Promise and also takes the handler table and an AbortSignal; `callWithHandlers` runs any of them.
  McpServer, A2ARouter,  the host classes Go, C# and Java generate from the same host-callbacks.json operations
  ACPServer              (targets/go_host.py): descriptor lists and handler tables only. Dispatch, routing, turns, stdio
                         framing and result encoding are Rust's.
"""

from __future__ import annotations

import json
import re

from spec import surface_constants, surface_functions, RUST_INTERNAL, pascal

SCALARS = {"string": "string", "integer": "number", "number": "number", "boolean": "boolean", "null": "null"}
IDENT = re.compile(r"^[A-Za-z_$][\w$]*$")
TOKEN = "cancellation_token"  # a request member taking a token id from ish_ffi_cancellation_token_create


def camel(op: str) -> str:
    parts = re.split(r"[._]", op)
    return parts[0] + "".join(p[:1].upper() + p[1:] for p in parts[1:])


OPERATIONS: set[str] = set()  # operation names a schema literal may carry; typed through the generated Op table


def literal(value) -> str:
    """A literal type; an operation name is spelled through the generated Op constant, as everywhere in the SDK."""
    return f"typeof Op.{pascal(value)}" if value in OPERATIONS else json.dumps(value)


DEFS: dict = {}  # $defs of the schema root being typed
SHARED: dict = {}  # shared $defs type name -> definition, emitted once as a named interface


def shared_def(definition) -> bool:
    """A `$defs` object with its own members and no nested reference or union is one named type shared by every
    operation that references it (an agent.run lifecycle observer is the type metrics.observer returns); any other
    reference stays a plain JSON value."""
    text = json.dumps(definition)
    return (isinstance(definition, dict) and definition.get("type") == "object" and bool(definition.get("properties"))
            and '"$ref"' not in text and '"oneOf"' not in text and '"anyOf"' not in text)


def ts_type(schema, depth: int = 0) -> str:
    """A TypeScript type for a JSON Schema (validation is Rust's; a shared `$defs` object is its named interface, other
    nested $refs are plain JSON values)."""
    if not isinstance(schema, dict) or not schema:
        return "JsonValue"
    if "$ref" in schema:
        name = schema["$ref"].removeprefix("#/$defs/")
        definition = DEFS.get(name)
        if not shared_def(definition):
            return "JsonValue"
        if SHARED.setdefault(pascal(name), definition) != definition:
            raise SystemExit(f"$defs/{name} differs between operation schemas")
        return pascal(name)
    if "const" in schema:
        return literal(schema["const"])
    if "enum" in schema:
        return " | ".join(literal(v) for v in schema["enum"]) or "JsonValue"
    for key in ("oneOf", "anyOf"):
        if key in schema:
            return " | ".join(sorted({ts_type(s, depth + 1) for s in schema[key]}))
    kind = schema.get("type")
    if isinstance(kind, list):
        return " | ".join(ts_type({**schema, "type": k}, depth) for k in kind)
    if kind in SCALARS:
        return SCALARS[kind]
    if kind == "array":
        inner = ts_type(schema.get("items"), depth + 1)
        return f"({inner})[]" if "|" in inner else f"{inner}[]"
    if kind == "object":
        props = schema.get("properties")
        if not props or depth >= 2:
            return "JsonObject"
        return "{ " + " ".join(member(k, v, k in set(schema.get("required") or []), depth + 1) for k, v in props.items()) + " }"
    return "JsonValue"


def member(name, schema, required, depth=0) -> str:
    key = name if IDENT.match(name) else json.dumps(name)
    return f"{key}{'' if required else '?'}: {ts_type(schema, depth)};"


def interface(name, schema, skip=()) -> list[str]:
    props = {k: v for k, v in (schema.get("properties") or {}).items() if k not in skip}
    required = set(schema.get("required") or [])
    desc = " ".join(str(schema.get("description") or schema.get("title") or name).split()).replace("*/", "* /")
    open_ = schema.get("additionalProperties") is not False
    L = [f"/** {desc} */", f"export interface {name} {{"]
    for k, v in props.items():
        d = v.get("description") if isinstance(v, dict) else None
        if d:
            L.append("  /** " + " ".join(str(d).split()).replace("*/", "* /") + " */")
        L.append("  " + member(k, v, k in required))
    if open_:
        L.append("  [key: string]: JsonValue | undefined;")
    L.append("}")
    return L


def ts_model_type(model, gt: str) -> str:
    """TypeScript type of a field's schema_model type: a named object type is its interface, a string enum the union of
    its values (so a literal and the enum member both fit)."""
    kind, arg = model.parse(gt)
    if kind == "scalar":
        return {"str": "string", "int": "number", "float": "number", "bool": "boolean"}.get(arg, "JsonValue")
    if kind == "struct":
        return arg
    if kind == "enum":
        return arg
    inner = ts_model_type(model, arg)
    return f"{inner}[]" if kind == "list" else f"{{ [key: string]: {inner} }}"


def nullable(schema) -> bool:
    if not isinstance(schema, dict):
        return False
    t = schema.get("type")
    return (isinstance(t, list) and "null" in t) or any(nullable(s) or (isinstance(s, dict) and s.get("type") == "null")
                                                        for s in schema.get("anyOf") or schema.get("oneOf") or [])


def shorthand(name: str, schema: dict) -> list[str]:
    """`<Type>.from<Member>` of a value type with a string shorthand (`x-ish-string-shorthand`): the value naming only that
    member, which Rust resolves (a bare string is accepted where the type is). A namespace merged with the interface."""
    member = (schema or {}).get("x-ish-string-shorthand")
    if not member:
        return []
    fn = "from" + member[:1].upper() + member[1:]
    return [f"/** Constructors of {{@link {name}}}. */", f"export namespace {name} {{",
            f"  /** The value naming only its {member} (the schema's string shorthand): Rust resolves the rest. */",
            f"  export function {fn}({member}: string): {name} {{", f"    return {{ {member} }};", "  }", "}"]


def model_interface(model, name: str) -> list[str]:
    st = model.structs[name]
    schema = st["schema"]
    props = schema.get("properties") or {}
    required = set(schema.get("required") or [])
    desc = " ".join(str(model.doc(name)).split()).replace("*/", "* /")
    L = [f"/** {desc} */", f"export interface {name} {{"]
    for k in props:
        if k not in st["fields"]:
            continue
        v = props[k]
        d = v.get("description") if isinstance(v, dict) else None
        if d:
            L.append("  /** " + " ".join(str(d).split()).replace("*/", "* /") + " */")
        t = ts_model_type(model, st["fields"][k])
        if nullable(v) and t != "JsonValue":
            t += " | null"
        key = k if IDENT.match(k) else json.dumps(k)
        L.append(f"  {key}{'' if k in required else '?'}: {t};")
    if st["open"]:
        L += ["  /** The members the Rust schema does not name (kept as received and sent as given). */",
              "  [key: string]: unknown;"]
    return L + ["}"] + shorthand(name, schema)


def model_enum(name: str, values: list) -> list[str]:
    """A string enum as the SDK spells its Op table: a const object of the values and the union type of the same name
    (an operation name is spelled through the generated Op constant, as everywhere in the SDK)."""
    doc = f"/** The values of {name} (a string the Rust schema restricts to these). */"
    L = [doc, f"export const {name} = {{"]
    L += [f"  {stem}: {f'Op.{pascal(value)}' if value in OPERATIONS else json.dumps(value)}," for stem, value in values]
    return L + ["} as const;", doc, f"export type {name} = (typeof {name})[keyof typeof {name}];"]


def render_types(spec) -> str:
    import schema_model  # noqa: PLC0415

    model = schema_model.model(spec)
    L = ["// Code generated by sdks/generator/generate.py; DO NOT EDIT.",
         "// The request and response types of every Rust operation and host entry point and the named types inside them",
         "// (crates/ish-core/schemas), named as every SDK names them (sdks/generator/schema_model.py).",
         'import type { JsonValue } from "../index.js";', 'import { Op } from "../ops_gen.js";', ""]
    OPERATIONS.update(spec.ops)
    SHARED.clear()
    SHARED.update(model.structs)
    for name, values in sorted(model.enums.items()):
        L += model_enum(name, values) + [""]
    for name in sorted(model.structs):
        L += model_interface(model, name) + [""]
    exposed = [(op, pair) for op, pair in sorted(model.ops.items()) if op not in RUST_INTERNAL]
    L += ["/** The request type of every operation an SDK exposes, by name (operation name -> type name). */",
          "export const RequestTypes: Readonly<Record<string, string>> = {"]
    L += [f"  [Op.{pascal(op)}]: {json.dumps(rq)}," for op, (rq, _) in exposed] + ["};", ""]
    L += ["/** The response type of every operation an SDK exposes, by name (JsonValue when the response is not a JSON object). */",
          "export const ResponseTypes: Readonly<Record<string, string>> = {"]
    L += [f"  [Op.{pascal(op)}]: {json.dumps(rs or 'JsonValue')}," for op, (_, rs) in exposed] + ["};", ""]
    return "\n".join(L).rstrip() + "\n"


def response_type(spec, op: str) -> str:
    """The TypeScript response type of an operation: its interface, or JsonValue when the response is not an object."""
    import schema_model  # noqa: PLC0415

    rs = schema_model.model(spec).ops[op][1]
    return f"ops.{rs}" if rs else "JsonValue"


def client_members(spec) -> str:
    """The typed operation methods of IshClient (inserted before the class tail)."""
    step = "(input: JsonObject) => unknown | Promise<unknown>"
    fallback = "(stepName: string, input: JsonObject) => unknown | Promise<unknown>"
    L = ["", "", "  /** Run a host-handler operation (ish_ffi_call_with_handlers), blocking: each handler receives the JSON object Rust",
         "   * passes and returns a JSON value on this thread (a pending promise ends the call with AsyncHandlerInSyncCallError);",
         "   * the handler names are sent as the operation's registered_handlers. `token` cancels the call. The response data. */",
         "  callWithHandlers<T = JsonObject>(operation: string, payload: JsonObject, handlers: HostHandlers, token?: bigint): T {",
         "    return parseJson(callHostOperationSync(operation, payload, handlers, token)) as T;", "  }",
         "", "  /** `callWithHandlers`, asynchronously: a handler may return a Promise; the signal cancels the call in Rust. */",
         "  async callWithHandlersAsync<T = JsonObject>(operation: string, payload: JsonObject, handlers: HostHandlers, signal?: AbortSignal): Promise<T> {",
         "    return parseJson(await callHostOperation(operation, payload, handlers, signal)) as T;", "  }"]
    # Graph and sequence runs whose steps the host serves by handler name (each handler receives the step input and returns
    # the step output), and `fallback` serves every other name. Without a fallback a graph sends its handler names as
    # registered_handlers (unless the request sets them), so Rust fails before running a step nobody serves.
    for kind, member, extra in (("Graph", "runWorkflowGraph", "{ registered_handlers: fallback === undefined ? Object.keys(handlers) : undefined, ...request }"),
                                ("Sequence", "runWorkflowSequence", "request")):
        call = (f"stringifyJson({extra}),\n      graphStepCallback(new Map(Object.entries(handlers)), fallback)")
        L += ["", f"  /** Runs a workflow {kind.lower()} (ish_ffi_workflow_{kind.lower()}_run; `request` is its JSON request), blocking: `handlers`",
              f"   * serve its steps by handler name and `fallback` every other name, on this thread (a pending promise ends the run",
              f"   * with AsyncHandlerInSyncCallError), and so are the requests of the client's host storage connector the request's",
              f"   * `handle` names. `token` cancels the run. The run's response. */",
              f"  workflow{kind}RunHandlers(request: JsonObject, handlers: Record<string, {step}>, fallback?: {fallback}, token?: bigint): JsonObject {{",
              f"    return parseJson(loadNativeAgentAddon().{member}Sync({call}, token, connectorRoute(this, request[\"handle\"]))) as JsonObject;", "  }",
              "", f"  /** `workflow{kind}RunHandlers`, asynchronously: a handler may return a Promise; the signal cancels the run in Rust. */",
              f"  async workflow{kind}RunHandlersAsync(request: JsonObject, handlers: Record<string, {step}>, fallback?: {fallback},",
              f"    signal?: AbortSignal): Promise<JsonObject> {{",
              f"    return parseJson(await loadNativeAgentAddon().{member}Json({call}, signal)) as JsonObject;", "  }"]
    L += ["", "  /** Runs one durable callback step; `execute` receives the step input (a pending promise ends the call with AsyncHandlerInSyncCallError).",
          "   * `token` cancels the call. The response. */",
          "  workflowCallbackStepRunHandler(request: JsonObject, execute: (input: JsonObject) => unknown | Promise<unknown>, token?: bigint): JsonObject {",
          "    return parseJson(loadNativeAgentAddon().runWorkflowCallbackStepSync(stringifyJson(request), graphStepCallback(new Map(), (_name, input) => execute(input)), token, connectorRoute(this, request[\"handle\"]))) as JsonObject;", "  }",
          "", "  /** `workflowCallbackStepRunHandler`, asynchronously: `execute` may return a Promise; the signal cancels the call in Rust. */",
          "  async workflowCallbackStepRunHandlerAsync(request: JsonObject, execute: (input: JsonObject) => unknown | Promise<unknown>, signal?: AbortSignal): Promise<JsonObject> {",
          "    return parseJson(await loadNativeAgentAddon().runWorkflowCallbackStepJson(stringifyJson(request), graphStepCallback(new Map(), (_name, input) => execute(input)), signal)) as JsonObject;", "  }"]
    L += ["", "  /** The callback serving `handlers` by the handler name of each request (a completion entry point's host handlers). */",
          "  private static hostTable(handlers: HostHandlers): (json: string, abandoned?: AbortSignal) => string | Promise<string> {",
          "    return (json, abandoned) => ((call) => jsonAnswer(handlers['served'].get(call.name)!(call.arguments, abandoned)))(parseJson(json) as { name: string; arguments: JsonObject });", "  }"]
    # The completion entry points serve a HostHandlers table by handler name (the same shape in every SDK).
    for method, member, doc in (("workflowGraphRun", "runWorkflowGraph", "a workflow graph"), ("workflowSequenceRun", "runWorkflowSequence", "a workflow sequence"),
                                ("workflowCallbackStepRun", "runWorkflowCallbackStep", "one durable callback step"),
                                ("transactionalSideEffectRun", "runTransactionalSideEffect", "a transactional side effect")):
        L += ["", f"  /** Runs {doc}; `handlers` serve its requests by handler name, on this thread (a pending promise ends the call with",
              "   * AsyncHandlerInSyncCallError), as do the requests of the client's host storage connector the request's `handle` names.",
              "   * `token` cancels the call. The response. */",
              f"  {method}(request: JsonObject, handlers: HostHandlers, token?: bigint): JsonObject {{",
              f"    return parseJson(loadNativeAgentAddon().{member}Sync(stringifyJson(request), IshClient.hostTable(handlers), token, connectorRoute(this, request[\"handle\"]))) as JsonObject;", "  }",
              "", f"  /** `{method}`, asynchronously: a handler may return a Promise; the signal cancels the call in Rust. */",
              f"  async {method}Async(request: JsonObject, handlers: HostHandlers, signal?: AbortSignal): Promise<JsonObject> {{",
              f"    return parseJson(await loadNativeAgentAddon().{member}Json(stringifyJson(request), IshClient.hostTable(handlers), signal)) as JsonObject;", "  }"]
    L += ["", "  /** Opens a Rust persistence handle over a host storage connector (query pushdown when it also implements StorageQuerier,",
          "   * unless options.scanMode is set, else scan mode); the returned PersistenceStore owns it. */",
          "  openStorageConnector(connector: StorageConnector | AsyncStorageConnector, options: {",
          '    mode?: "Memory" | "DiskSync" | "Tiered"; capacity?: number; overflowPolicy?: "Reject" | "ForceFlush" | "Block"; scanMode?: boolean;',
          "    workflowAdapter?: boolean;",
          "  } = {}): PersistenceStore {",
          '    // The methods the connector implements are host facts; Rust decides between pushdown and scan mode.',
          '    const implemented = (names: string[]) => names.some((name) => typeof (connector as unknown as Record<string, unknown>)[name] === "function");',
          '    const dispatch = storageConnectorDispatch(connector);',
          '    // A blocking call gets a pending result back and Rust ends it with async_handler_in_sync_call.',
          '    const syncCallback = (request: string) => dispatch(request) as string;',
          '    const asyncCallback = async (request: string) => await dispatch(request);',
          '    const handle = loadNativeAgentAddon().createStorageConnector(stringifyJson({',
          '      scan_mode: options.scanMode,',
          '      connector_query: implemented(["query", "queryAsync"]),',
          '      connector_scan: implemented(["scan", "scanAsync"]),',
          '      mode: options.mode,',
          '      capacity: options.capacity,',
          '      overflow_policy: options.overflowPolicy,',
          '      workflow_adapter: options.workflowAdapter,',
          '    }), asyncCallback);',
          '    registerStorageCallback(this, handle, syncCallback);',
          '    return PersistenceStore.fromHandle(this, handle);', "  }",
          "", "  /** Opens a Rust persistence handle whose durable workflow step storage is served by the host store; the returned PersistenceStore owns it. */",
          "  openWorkflowStepStore(steps: WorkflowStepStore | AsyncWorkflowStepStore): PersistenceStore {",
          '    const dispatch = workflowAdapterDispatch(steps);',
          '    const syncCallback = (request: string) => dispatch(request) as string;',
          '    const handle = loadNativeAgentAddon().createStorageConnector(stringifyJson({ workflow_adapter: true }),',
          '      async (request: string) => await dispatch(request));',
          '    registerStorageCallback(this, handle, syncCallback);',
          '    return PersistenceStore.fromHandle(this, handle);', "  }"]
    for op in spec.ops:
        if op in RUST_INTERNAL:
            continue
        req = spec.schemas[op]["request_schema"]
        required = [k for k in (req.get("required") or []) if k != spec.host_ops.get(op, {}).get("registered_field")]
        rq, rs, m = f"ops.{pascal(op)}Request", response_type(spec, op), camel(op)
        arg = f"request: {rq}" if required or op in spec.host_ops else f"request?: {rq}"
        if op in spec.host_ops:
            L += ["", f"  /** Calls Rust operation Op.{pascal(op)} with the host handlers Rust dispatches to (ish_ffi_call_with_handlers),",
                  "   * blocking: the handlers run on this thread; `token` cancels the call. */",
                  f"  {m}({arg}, handlers: HostHandlers, token?: bigint): {rs} {{",
                  f"    return this.callWithHandlers<{rs}>(Op.{pascal(op)}, {{ ...request }} as JsonObject, handlers, token);", "  }",
                  "", f"  /** `{m}`, asynchronously: a handler may return a Promise; the signal cancels the call in Rust. */",
                  f"  async {m}Async({arg}, handlers: HostHandlers, signal?: AbortSignal): Promise<{rs}> {{",
                  f"    return parseJson(await callHostOperation(Op.{pascal(op)}, {{ ...request }} as JsonObject, handlers, signal)) as {rs};", "  }"]
        else:
            L += ["", f"  /** Calls Rust operation Op.{pascal(op)}. */", f"  {m}({arg}): {rs} {{",
                  f"    return this.invoke<{rs}>(Op.{pascal(op)}, {{ ...request }} as unknown as StorageJsonObject);", "  }"]
            if TOKEN not in (req.get("properties") or {}):
                L += ["", f"  /** Calls Rust operation Op.{pascal(op)} off the event loop. */", f"  {m}Async({arg}): Promise<{rs}> {{",
                      f"    return invokeRustOperationAsync<{rs}>(Op.{pascal(op)}, {{ ...request }});", "  }"]
            if TOKEN in (req.get("properties") or {}):
                # Rust ends the call with stream_cancelled when the token it names fires: the AbortSignal maps to it
                L += ["", f"  /** Calls Rust operation Op.{pascal(op)} off the event loop. Aborting signal cancels the native token sent as",
                      f"   * {TOKEN} (unless the request sets one), so Rust ends the call with stream_cancelled. */",
                      f"  {m}Async({arg}, signal?: AbortSignal): Promise<{rs}> {{",
                      f"    if (request?.{TOKEN} != null) return invokeRustOperationAsync<{rs}>(Op.{pascal(op)}, {{ ...request }});",
                      "    return loadNativeAgentAddon().withCancellation(signal, (token) =>",
                      f"      invokeRustOperationAsync<{rs}>(Op.{pascal(op)}, {{ ...request, {TOKEN}: token }}));", "  }"]
    return "\n".join(L)


def render_functions(spec) -> str:
    """The stateless module functions of surface/functions.json: one exported function per Rust operation, without a client,
    on the process-wide native library. The request is the operation's request type; a `result` field is returned alone."""
    L = ["", "", "// The stateless module functions (sdks/generator/surface/functions.json): one Rust operation each, no client."]
    for fn in surface_functions():
        op, res = fn["op"], fn["result"]
        if op is None:  # the generic entry point
            L += ["", "/** Calls any Rust operation by name on the process-wide native library and returns its data. */",
                  f"export function {camel(fn['name'])}(operation: string, payload: JsonObject = {{}}): JsonValue {{",
                  "  return invokeRustOperation<JsonValue>(operation, payload);", "}"]
            continue
        required = spec.schemas[op]["request_schema"].get("required")
        rq, rs = f"ops.{pascal(op)}Request", response_type(spec, op)
        arg = f"request: {rq}" if required else f"request?: {rq}"
        ret = rs if res == "*" else f"{rs}[{json.dumps(res)}]"
        tail = "" if res == "*" else f".{res}"
        L += ["", f"/** Calls Rust operation Op.{pascal(op)} on the process-wide native library." + ("" if res == "*" else f" Returns the response's {res!r} field.") + " */",
              f"export function {camel(fn['name'])}({arg}): {ret} {{",
              f"  return invokeRustOperation<{rs}>(Op.{pascal(op)}, {{ ...request }} as unknown as JsonObject){tail};", "}"]
    L += ["", "/** Restores the delegation in effect before withDelegation. */", "export interface DelegationScope {", "  close(): void;", "}",
          "", "/** Makes delegation (Rust's delegation object) the ambient one of this async context until the scope closes: agent runs started",
          " * there forward it to Rust, which enforces the depth and cycle rules. Host subagent calls set it for their body. */",
          "export function withDelegation(delegation: JsonObject | undefined): DelegationScope {", "  return { close: enterDelegation(delegation) };", "}",
          "", "/** The delegation in effect in this async context (set by a host subagent call or withDelegation), or undefined. */",
          "export function delegationFromContext(): JsonObject | undefined {", "  return ambientDelegation();", "}"]
    for c in surface_constants():
        L += ["", f"/** Module constant {c['name']!r} (sdks/generator/surface/functions.json). */", f"export const {camel(c['name'])}: {c['type'] == 'string' and 'string' or 'boolean'} = {json.dumps(c['value'])};"]
    return "\n".join(L)


def render_hosts(spec) -> str:
    ops = spec.host_ops
    mcp = ops["mcp.server.handle"]
    (acp_name,) = ops["acp.serve_rpc"]["fixed"]
    b64, mime = mcp["binary"]
    stdio = ops["mcp.server.serve_stdio"]
    read_name, write_name = stdio["reserved"]
    lists = [fld for _, fld, _ in mcp["kinds"]]
    fields = ", ".join([f"{fld}: this.{camel(fld)}" for fld in lists])
    L = ["", "", "/** Serves MCP over JSON-RPC. Rust parses, dispatches and completes every message; the host supplies the tool, resource,",
         " * template, prompt and completion handlers it registers here. Every handler receives the JSON object Rust passes (a tool,",
         " * template or prompt its arguments object, a resource {uri}, the completion handler {reference, argument, context}) and may",
         " * return a Promise. A Uint8Array result of a resource or template handler is binary content. The first descriptor of a key",
         " * wins. */",
         "export class McpServer {", "  private readonly handlers = new Map<string, HostHandler>();", "  private instructions: string | undefined;",
         "  private catalogPageSize: number | undefined;"]
    L += [f"  private readonly {camel(fld)}: JsonObject[] = [];" for fld in lists]
    L += ["", "  /** name and version are reported by initialize; undefined leaves Rust's defaults. */",
          "  constructor(private readonly client: IshClient, private readonly name?: string, private readonly version?: string) {}", "",
          "  /** Sets the instructions text returned by initialize. */", "  setInstructions(text: string): void {", "    this.instructions = text;", "  }", "",
          "  /** Sets the items per tools/resources/prompts list page (Rust's default when never set). */",
          "  setCatalogPageSize(size: number): void {", "    this.catalogPageSize = size;", "  }"]
    for kind, fld, key in mcp["kinds"]:
        binary = kind in ("resource", "template")
        handler = "binaryResult(handler)" if binary else "handler"
        L += ["", f"  /** Lists a {kind} descriptor ({key} is required) and serves it with handler. The first descriptor of a {key} wins. */",
              f"  add{pascal(kind)}(descriptor: JsonObject, handler: HostHandler): void {{",
              f"    const {{ handler: name }} = this.client.mcpServerRegister({{ kind: {json.dumps(kind)}, descriptor, has_handler: handler != null }});",
              f"    this.{camel(fld)}.push({{ ...descriptor }});",
              f"    this.handlers.has(name) || this.handlers.set(name, {handler});", "  }"]
    for fixed in mcp["fixed"]:
        L += ["", f"  /** Serves the {fixed} handler. */", f"  set{pascal(fixed)}(handler: HostHandler): void {{",
              f"    this.handlers.set({json.dumps(fixed)}, handler);", "  }"]
    common = (f"{fields}, ...given(\"server_name\", this.name), ...given(\"server_version\", this.version), "
              "...given(\"instructions\", this.instructions)")

    def served(op: str) -> str:
        """The fields both MCP operations send, and the catalog page size where the operation's request takes it."""
        paged = "catalog_page_size" in spec.schemas[op]["request_schema"].get("properties", {})
        return common + (", ...given(\"catalog_page_size\", this.catalogPageSize)" if paged else "")

    L += ["", f"  /** Wraps bytes as the binary resource result Rust encodes ({b64}, {mime}). */",
          "  static binaryContent(data: Uint8Array, mimeType?: string): JsonObject {", "    return binaryContent(data, mimeType);", "  }", "",
          "  /** Handles one JSON-RPC message (an object or a raw JSON line), blocking: the handlers run on this thread (one",
          "   * returning a pending promise ends the call with AsyncHandlerInSyncCallError); `token` cancels it. Null when the",
          "   * message needs no response. */",
          "  handleRequest(request: JsonObject | string, token?: bigint): JsonObject | null {",
          f"    const out = this.client.mcpServerHandle({{ request, {served('mcp.server.handle')} }} as ops.McpServerHandleRequest, new HostHandlers(this.handlers), token);",
          "    return (out.response ?? null) as JsonObject | null;", "  }", "",
          "  /** `handleRequest`, asynchronously: handlers may return promises; the signal cancels the call in Rust. */",
          "  async handleRequestAsync(request: JsonObject | string, signal?: AbortSignal): Promise<JsonObject | null> {",
          f"    const out = await this.client.mcpServerHandleAsync({{ request, {served('mcp.server.handle')} }} as ops.McpServerHandleRequest, new HostHandlers(this.handlers), signal);",
          "    return (out.response ?? null) as JsonObject | null;", "  }", "",
          "  /** Serves one JSON-RPC message per line until the input ends (Rust's mcp.server.serve_stdio: framing, line limit and",
          "   * error responses are Rust's), blocking: the handlers run on this thread. `input` and `output` are a file descriptor",
          "   * or a stream (an omitted one is the process's standard input or output, read and written by Rust); a stream is read",
          "   * as far as it holds data (see stdioReader). The number of messages handled. */",
          "  serveStdio(input?: Readable | number, output?: Writable | number, token?: bigint): number {",
          f"    const table = new HostHandlers([...this.handlers, ...Object.entries(stdioReader({json.dumps(read_name)}, input)), ...Object.entries(stdioWriter({json.dumps(write_name)}, output, true))]);",
          f"    return this.client.mcpServerServeStdio({{ {served('mcp.server.serve_stdio')} }} as ops.McpServerServeStdioRequest, table, token).messages;",
          "  }", "",
          "  /** `serveStdio` asynchronously, over the same `input` and `output`. Resolves to the number of messages handled. */",
          "  async serveStdioAsync(input?: Readable | number, output?: Writable | number, signal?: AbortSignal): Promise<number> {",
          f"    const table = new HostHandlers([...this.handlers, ...Object.entries(stdioReader({json.dumps(read_name)}, input)), ...Object.entries(stdioWriter({json.dumps(write_name)}, output, false))]);",
          f"    const out = await this.client.mcpServerServeStdioAsync({{ {served('mcp.server.serve_stdio')} }} as ops.McpServerServeStdioRequest, table, signal);",
          "    return out.messages;", "  }", "}", "",
          "/** An A2A message log whose endpoints are host handlers. Rust creates, routes and records messages; send routes through",
          " * Rust, which runs the recipient's handler with the message. */",
          "export class A2ARouter {", "  private readonly endpoints = new Map<string, HostHandler>();", "  private closed = false;",
          "  /** The Rust a2a handle. */", "  readonly handle: string;", "",
          "  /** Creates the Rust message log; omitted limits leave Rust's defaults. */",
          "  constructor(private readonly client: IshClient, options: { maxMessages?: number; maxBytes?: number } = {}) {",
          "    this.handle = client.a2aCreate({ ...given(\"max_messages\", options.maxMessages), ...given(\"max_bytes\", options.maxBytes) }).handle;", "  }", "",
          "  /** Registers the endpoint in Rust and serves it with handler, which receives the message. */",
          "  registerEndpoint(name: string, handler: HostHandler): void {", "    this.client.a2aEndpointRegister({ handle: this.handle, name, has_handler: handler != null });",
          "    this.endpoints.set(name, handler);", "  }", "",
          "  /** Removes the endpoint in Rust and drops its handler; reports whether Rust knew the endpoint. */",
          "  unregisterEndpoint(name: string): boolean {", "    this.endpoints.delete(name);",
          "    return this.client.a2aEndpointUnregister({ handle: this.handle, name }).removed === true;", "  }", "",
          "  /** Builds a message in Rust (identity and timestamp are Rust's). */",
          "  createMessage(sender: string, recipient: string, action: string, payload: JsonValue, correlationId?: string): JsonObject {",
          "    return this.client.a2aMessageCreate({ handle: this.handle, sender, recipient, action, payload, ...given(\"correlation_id\", correlationId) })",
          "      .message as unknown as JsonObject;", "  }", "",
          "  /** Appends a message to the Rust log; false when Rust refuses it. */",
          "  appendMessage(message: JsonObject): boolean {", "    return this.client.a2aMessageAppend({ handle: this.handle, message }).appended;", "  }", "",
          "  /** Records and routes a message in Rust without running a handler; returns Rust's routing answer. */",
          "  route(message: JsonObject): ops.A2aMessageRouteResponse {", "    return this.client.a2aMessageRoute({ handle: this.handle, message });", "  }", "",
          "  /** Routes message through Rust: {status: dispatched, result} with the recipient handler's result, or Rust's",
          "   * unknown_recipient / history_full answer. Blocking: the handler runs on this thread (a pending promise ends the",
          "   * call with AsyncHandlerInSyncCallError); `token` cancels it. */",
          "  send(message: JsonObject, token?: bigint): ops.A2aMessageSendResponse {",
          "    return this.client.a2aMessageSend({ handle: this.handle, message }, new HostHandlers(this.endpoints), token);", "  }", "",
          "  /** `send`, asynchronously: the handler may return a promise; the signal cancels the call in Rust. */",
          "  sendAsync(message: JsonObject, signal?: AbortSignal): Promise<ops.A2aMessageSendResponse> {",
          "    return this.client.a2aMessageSendAsync({ handle: this.handle, message }, new HostHandlers(this.endpoints), signal);", "  }", "",
          "  /** Creates a message in Rust and sends it (blocking); returns what send returns. */",
          "  request(sender: string, recipient: string, action: string, payload: JsonValue, token?: bigint): ops.A2aMessageSendResponse {",
          "    return this.send(this.createMessage(sender, recipient, action, payload), token);", "  }", "",
          "  /** `request`, asynchronously; resolves to what sendAsync resolves to. */",
          "  requestAsync(sender: string, recipient: string, action: string, payload: JsonValue, signal?: AbortSignal): Promise<ops.A2aMessageSendResponse> {",
          "    return this.sendAsync(this.createMessage(sender, recipient, action, payload), signal);", "  }", "",
          "  /** The recorded messages, optionally of one correlation id and at most limit of them. */",
          "  history(correlationId?: string, limit?: number): JsonObject[] {",
          "    return this.client.a2aHistory({ handle: this.handle, ...given(\"correlation_id\", correlationId), ...given(\"limit\", limit) }).messages as unknown as JsonObject[];", "  }", "",
          "  /** Rust's message log statistics. */", "  stats(): ops.A2aStatsResponse {", "    return this.client.a2aStats({ handle: this.handle });", "  }", "",
          "  /** Empties the Rust message log. */", "  clear(): void {", "    this.client.a2aClear({ handle: this.handle });", "  }", "",
          "  /** Releases the Rust handle and drops every endpoint handler. */", "  close(): void {", "    if (this.closed) return;",
          "    this.client.handleClose({ handle: this.handle });", "    this.endpoints.clear();",
          "    this.closed = true;", "  }", "}", "",
          f"/** Runs the agent turn Rust asks for (handler {acp_name!r}); sessionId is null when Rust names no session. */",
          "export type ACPAgentRunner = (prompt: string, sessionId: string | null, signal?: AbortSignal) => string | Promise<string>;", "",
          "/** Serves ACP JSON-RPC. Rust plans every message and completes prompt turns; the runner runs the agent turn Rust asks for. */",
          "export class ACPServer {", "  private readonly handlers = new Map<string, HostHandler>();", "  private closed = false;",
          "  /** The Rust acp handle. */", "  readonly handle: string;", "",
          "  /** Creates the Rust ACP manager; setRunner supplies the agent turns. */", "  constructor(private readonly client: IshClient) {",
          "    this.handle = client.acpCreate().handle;", "  }", "",
          "  /** Serves the agent turns Rust asks for with runner. */", "  setRunner(runner: ACPAgentRunner): void {",
          f"    this.handlers.set({json.dumps(acp_name)}, (args, signal) => runner(args[\"prompt\"] as string, (args[\"session_id\"] ?? null) as string | null, signal));",
          "  }", "",
          "  /** Handles one ACP JSON-RPC request line, blocking: the runner runs on this thread (a pending promise ends the call",
          "   * with AsyncHandlerInSyncCallError); `token` cancels it. Rust's JSON-RPC response (null when Rust sends none). */",
          "  handleRpc(request: string, token?: bigint): JsonObject | null {",
          "    const out = this.client.acpServeRpc({ handle: this.handle, request }, new HostHandlers(this.handlers), token);",
          "    return (out.response ?? null) as JsonObject | null;", "  }", "",
          "  /** `handleRpc`, asynchronously: the runner may return a promise; the signal cancels the call in Rust. */",
          "  async handleRpcAsync(request: string, signal?: AbortSignal): Promise<JsonObject | null> {",
          "    const out = await this.client.acpServeRpcAsync({ handle: this.handle, request }, new HostHandlers(this.handlers), signal);",
          "    return (out.response ?? null) as JsonObject | null;", "  }", "",
          "  /** The stored status of a session, or undefined when Rust does not know it. */",
          "  sessionStatus(sessionId: string): string | undefined {",
          "    return this.client.acpSessionStatus({ handle: this.handle, session_id: sessionId }).status ?? undefined;", "  }", "",
          "  /** Releases the Rust handle. */", "  close(): void {", "    if (this.closed) return;",
          "    this.client.handleClose({ handle: this.handle });", "    this.closed = true;", "  }", "}"]
    return "\n".join(L)
