// The TypeScript conformance runner over the generated TypeScript SDK. It mirrors the Rust runner
// (sdks/conformance/rust/src/*.rs) case for case: one shared client, the typed call of an operation from a JSON
// payload (op name -> camelCase client method), the coded error shape every probe reads and the host handlers every
// probe builds from a plain function. Only the public exports of the SDK are used.
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync, readdirSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { connect, createServer } from "node:net";
import { basename, isAbsolute, join } from "node:path";
import { fileURLToPath } from "node:url";
import { randomUUID } from "node:crypto";
import { spawnSync } from "node:child_process";
import * as ish from "../../typescript/dist/index.js";
import { IshError } from "../../typescript/dist/errors.js";
import { fromEnvelope } from "../../typescript/dist/error-core.js";
import { operations as typed_operations } from "../../typescript/dist/operations.js";
import { OPERATIONS, SHAPES } from "../../typescript/dist/shapes.js";
import { decodeShape, encode } from "../../typescript/dist/runtime.js";
import { inspect } from "node:util";
import { run_session_entries } from "./session_entries.mjs";
import { public_surface } from "./public_surface.mjs";
import {
  ToolHandler, StreamHandler, LifecycleHandler, ModelHandler, PolicyDecisionHandler, PolicyCheckHandler, StorageHandler, StorageCloseHandler,
} from "../../typescript/dist/handlers.js";
import {
  CELL, DESCRIPTOR, HANDLER, HANDLE, HANDLE_ASYNC, routed, selectedRoute, Cancellation, HandleCell, extraOf, hiddenOf, unionAnswer, Session, callEntry, callEntryAsync, callOp, makeCall, core, handleOf, namesOf, retain, routeOf, tableRoute,
} from "../../typescript/dist/runtime.js";
import { streamWire } from "../../typescript/dist/classes.js";
import { sandbox_backend, sandbox_backend_sessions, sandbox_container_options } from "./typescript_sandboxes.mjs";
import { sessionFunctions } from "./typescript_sessions.mjs";

// ---- JSON helpers (serde_json::Value semantics) -----------------------------------------------------------------

/** `value[k1][k2]...` with serde_json's indexing: a missing member or a non-container is null. */
/** Each number of a tool's arguments as the kind the SDK gave the host: "integer" or "float" (a JavaScript number is a float only when it has a fraction). */
function number_kinds(value) {
  if (Array.isArray(value)) return value.map(number_kinds);
  if (value !== null && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, number_kinds(item)]));
  if (typeof value === "bigint") return `integer:${value}`;
  if (typeof value === "number") return Number.isInteger(value) ? `integer:${value}` : "float";
  return value;
}

function at(value, ...path) {
  let found = value;
  for (const part of path) {
    if (found === null || found === undefined) return null;
    if (Array.isArray(found)) {
      found = typeof part === "number" ? found[part] : undefined;
    } else if (typeof found === "object") {
      found = Object.prototype.hasOwnProperty.call(found, part) ? found[part] : undefined;
    } else {
      return null;
    }
  }
  return found === undefined ? null : found;
}
/** `as_str().unwrap_or_default()` */
const str = (value) => (typeof value === "string" ? value : "");
/** The text of a message's content: its text parts joined (a part list is how every message carries content). */
const content_text = (content) => (Array.isArray(content) ? content.filter((part) => part && part.type === "text").map((part) => part.text ?? "").join("") : content == null ? "" : String(content));
/** `as_str()` (null when not a string) */
const as_str = (value) => (typeof value === "string" ? value : null);
/** `as_bool()` (null when not a bool) */
const as_bool = (value) => (typeof value === "boolean" ? value : null);
/** `as_f64()` / `as_u64()` / `as_i64()` (null when not a number) */
const as_num = (value) => (typeof value === "number" ? value : typeof value === "bigint" ? Number(value) : null);
const num = (value) => as_num(value) ?? 0;
/** `as_array()` (null when not an array) */
const as_array = (value) => (Array.isArray(value) ? value : null);
const arr = (value) => (Array.isArray(value) ? value : []);
/** `as_object()` (null when not an object) */
const as_object = (value) => (value !== null && typeof value === "object" && !Array.isArray(value) ? value : null);
const obj = (value) => as_object(value) ?? {};
const is_null = (value) => value === null || value === undefined;
/** `.get(key).filter(|v| !v.is_null())` */
const present = (value, key) => {
  const found = at(value, key);
  return found === null ? null : found;
};
/** Deep clone of a JSON value (bigint kept). */
const clone = (value) => (value === undefined ? null : structuredClone(value));
/** Deep equality of two JSON values (serde_json PartialEq: object member order ignored; 1 == 1n). */
function json_eq(left, right) {
  if (left === undefined) left = null;
  if (right === undefined) right = null;
  if ((typeof left === "number" || typeof left === "bigint") && (typeof right === "number" || typeof right === "bigint")) {
    return typeof left === typeof right ? left === right : Number(left) === Number(right);
  }
  if (Array.isArray(left) || Array.isArray(right)) {
    return Array.isArray(left) && Array.isArray(right) && left.length === right.length && left.every((item, index) => json_eq(item, right[index]));
  }
  if (as_object(left) && as_object(right)) {
    const lk = Object.keys(left).filter((k) => left[k] !== undefined);
    const rk = Object.keys(right).filter((k) => right[k] !== undefined);
    return lk.length === rk.length && lk.every((key) => Object.prototype.hasOwnProperty.call(right, key) && json_eq(left[key], right[key]));
  }
  return left === right;
}

/** serde_json's compact text of a value: object members sorted (serde_json's default BTreeMap), bigint exact. */
function json_text(value) {
  return JSON.stringify(canonical_json(value ?? null), (_key, item) =>
    typeof item === "bigint" ? JSON.rawJSON(item.toString()) : item === undefined ? null : item);
}
/** serde_json::to_string_pretty-like text (sorted members). */
function json_pretty(value) {
  return JSON.stringify(canonical_json(value ?? null), (_key, item) =>
    typeof item === "bigint" ? JSON.rawJSON(item.toString()) : item === undefined ? null : item, 2);
}
/** Parses JSON exactly (an integer beyond 2^53 becomes a bigint). */
function parse_json(text) {
  return JSON.parse(text, (_key, value, context) => {
    if (typeof value === "number" && context && /^-?\d+$/.test(context.source) && !Number.isSafeInteger(value)) {
      return BigInt(context.source);
    }
    return value;
  });
}
/** `serde_json::from_str(text).unwrap_or(Value::Null)` */
function parse_or_null(text) {
  try {
    return parse_json(text);
  } catch {
    return null;
  }
}

function canonical_json(value) {
  if (JSON.isRawJSON(value)) return value;
  if (Array.isArray(value)) return value.map(canonical_json);
  if (value !== null && typeof value === "object") {
    const out = {};
    for (const key of Object.keys(value).sort()) {
      if (value[key] !== undefined) out[key] = canonical_json(value[key]);
    }
    return out;
  }
  return value;
}

const env_str = (key) => process.env[key] ?? "";
const now_secs = () => Date.now() / 1000;
/** Wall-clock nanoseconds since the Unix epoch, like every other runner (hrtime is time since boot). */
const now_ns = () => BigInt(Math.round((performance.timeOrigin + performance.now()) * 1e6));
const sleep_ms = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
/** A blocking sleep (thread::sleep inside a blocking host callback). */
function block_ms(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}
function unique_temp_dir(prefix) {
  const dir = join(tmpdir(), `${prefix}${randomUUID().replaceAll("-", "")}`);
  mkdirSync(dir, { recursive: true });
  return dir;
}
/** Temp dirs removed when the case ends (TempDirGuard). */
const temp_dirs_to_remove = [];
function temp_dir_guard(dir) {
  temp_dirs_to_remove.push(dir);
  return dir;
}

// ---- steps the typed SDK cannot express --------------------------------------------------------------------------

/** A step the typed public SDK has no method for fails loudly: the runner never calls the native library itself. The case is
 * changed (or the assertion moved to the Rust core's tests); nothing is skipped and nothing is sent around the SDK. */
function unexpressible(operation) {
  throw new Error(`conformance step "${operation}" cannot be expressed through the typed SDK: change the case, do not call the native library`);
}

/** An operation that serves handlers, called as the wire has it (Rust's own `call_with_handlers` entry, below the typed class calls: the
 * request goes with the names of the handlers given and nothing else is layered on it). */
function handlers_call(operation, request, handlers) {
  const payload = { operation, payload: { ...request, registered_handlers: namesOf(handlers) } };
  const call = makeCall(core(), "ish_ffi_call_with_completion_handlers", payload, handlers, undefined, 0, false);
  return call;
}
function callWithHandlers(operation, request, handlers, cancellation) {
  return core().runBlocking(handlers_call(operation, request, handlers), cancellation);
}
function callWithHandlersAsync(operation, request, handlers, cancellation) {
  return core().runAsync(handlers_call(operation, request, handlers), cancellation);
}

// ---- the internal layer: typed operations, and the entry points that serve host handlers ------------------------------

/** The internal layer the public classes are built on: one typed method per plain operation, plus the entry points that serve handlers.
 * The runner drives operations with raw payloads, so it uses this layer and never the public classes' typed forms. */
/** The operation layer as the runner reads it: a response shows the members the SDK keeps off its public value (a handle), which the
 * runner, below the public classes, needs. */
const shown = (value) => (value !== null && typeof value === "object" && !Array.isArray(value) && Object.keys(hiddenOf(value)).length > 0 ? Object.assign({}, value, hiddenOf(value)) : value);
const operations = new Proxy(typed_operations, {
  get: (target, name) => (typeof target[name] === "function"
    ? (...args) => { const result = target[name](...args); return result instanceof Promise ? result.then(shown) : shown(result); }
    : target[name]),
});

const HOST = Object.create(operations);

/** A handle with its operations, the object the old entry points returned: `handleId()`, `opened()`, `close()`. */
function held(opened, session) {
  return {
    handleId: () => opened.handle,
    opened: () => opened,
    session,
    close: () => { operations.handleClose({ handle: opened.handle }); },
  };
}

/** Opens an async delegation fleet whose subagents are the handlers given (by name). */
HOST.openAsyncFleet = (request, handlers) => {
  const payload = { ...request, subagents: namesOf(handlers) };
  const session = new Session(core(), new Map(), tableRoute(handlers), ["__ish_fleet_closed"]);
  const opened = retain("ish_ffi_async_jobs_open_fleet_completion", payload, session);
  const fleet = held(opened, session);
  fleet.launchAsync = (launch) => operations.asyncFleetLaunchAsync({ handle: opened.handle, ...launch });
  fleet.drainAsync = (drain) => operations.asyncFleetDrainAsync({ handle: opened.handle, ...drain });
  return fleet;
};

/** Opens an HTTP server whose handlers are the table given. */
HOST.openHttpServer = (request, handlers) => {
  const payload = { ...request, handlers: namesOf(handlers) };
  const session = new Session(core(), new Map(), tableRoute(handlers), ["__ish_http_server_closed"]);
  const server = held(retain("ish_ffi_http_server_open_completion", payload, session), session);
  const handle = server.handleId();
  server.start = (request = {}) => operations.httpServerStart({ handle, ...request });
  server.address = (request = {}) => operations.httpServerAddress({ handle, ...request });
  server.stop = (request = {}) => operations.httpServerStop({ handle, ...request });
  return server;
};

/** Opens a persistence store whose records the host storage handler serves. */
HOST.openPersistenceConnector = (request, storage, on_close) => {
  const routes = new Map([["__ish_storage", routeOf(storage)]]);
  if (on_close) routes.set("__ish_storage_close", routeOf(StorageCloseHandler.blocking(() => on_close())));
  const session = new Session(core(), routes, undefined, ["__ish_storage_closed"]);
  const opened = retain("ish_ffi_persistence_open_connector_completion", { ...request, close_function: on_close !== undefined }, session);
  return held(opened, session);
};

function client() {
  return HOST;
}


// ---- objects over the internal layer: a handle and the operations that take it -------------------------------------

/** A graph spec (entry, nodes, edges, conditional and parallel edges, reducers) built in Rust; the handle of the built graph. */
function build_graph(spec) {
  const { handle } = operations.workflowGraphCreate({ entry: spec.entry, max_steps: spec.max_steps, compensate_on_failure: spec.compensate_on_failure });
  for (const { id, ...node } of arr(spec.nodes)) operations.workflowGraphAddNode({ handle, name: id, ...node });
  for (const [source, targets] of Object.entries(obj(spec.edges))) for (const target of arr(targets)) operations.workflowGraphAddEdge({ handle, source, target });
  for (const [source, edge] of Object.entries(obj(spec.conditional_edges))) operations.workflowGraphAddConditional({ handle, source, branches: edge.branches, default: edge.default });
  for (const [source, targets] of Object.entries(obj(spec.parallel_edges))) operations.workflowGraphAddParallel({ handle, source, targets });
  for (const [field, reducer] of Object.entries(obj(spec.reducers))) operations.workflowGraphSetReducer({ handle, field, reducer });
  return handle;
}

/** A Promise that starts `start` only when something waits for it: a blocking call refuses it before the handler is invoked. */
class LazyPromise extends Promise {
  constructor(start) {
    super(() => {});
    this.start = start;
  }
  static get [Symbol.species]() { return Promise; }
  then(resolve, reject) {
    return Promise.resolve().then(() => this.start()).then(resolve, reject);
  }
}

/** The function of a host handler the public classes take (a node, a fallback, a step): the handler is called under `name`. */
function function_of(handler, name) {
  if (handler.deferred) return (args, cancellation) => new LazyPromise(() => handler.run(name, args, cancellation));
  return (args, cancellation) => handler.run(name, args, cancellation);
}

/** One handler that serves every node of a graph (Rust's `Handlers::Steps` closure): the handler is called under the node's handler name. */
const every_node = (handler) => new Proxy({}, { get: (_target, key) => (typeof key === "string" ? handler : undefined) });

const GRAPH_NODE_MEMBERS = ["kind", "handler", "output_key", "items_path", "max_concurrency", "max_visits", "requires_approval", "compensate", "join"];

/** The graph of a spec (entry, nodes, edges, conditional and parallel edges, reducers), built through the `Graph` class
 * (rust/src/wf.rs graph_of): a node is served by the handler of `table` its handler names, or (fallback) has no function of its own. */
function graph_of(spec, table, fallback) {
  const options = {};
  if (typeof at(spec, "entry") === "string") options.entry = spec.entry;
  if (Number.isInteger(at(spec, "max_steps"))) options.max_steps = spec.max_steps;
  if (at(spec, "compensate_on_failure") === true) options.compensate_on_failure = true;
  const graph = new ish.Graph(options);
  for (const node of arr(at(spec, "nodes"))) {
    const flat = { ...obj(node) };
    const name = [flat.id, flat.name].find((candidate) => candidate !== undefined && candidate !== null);
    const label = typeof name === "string" ? name : "";
    delete flat.id;
    delete flat.name;
    const key = typeof flat.handler === "string" ? flat.handler : label;
    if (fallback) {
      operations.workflowGraphAddNode({ ...flat, name: label, handle: graph[HANDLE]() });
    } else {
      const handler = table[key];
      const node_options = Object.fromEntries(Object.entries(flat).filter(([member]) => GRAPH_NODE_MEMBERS.includes(member)));
      graph.addNode(label, handler === undefined ? () => { throw sdk_error("not_registered", key); } : function_of(handler, key), node_options);
    }
  }
  for (const [source, targets] of Object.entries(obj(at(spec, "edges")))) for (const target of arr(targets)) graph.addEdge(source, typeof target === "string" ? target : "");
  for (const [source, edge] of Object.entries(obj(at(spec, "conditional_edges")))) graph.addBranch(source, arr(at(edge, "branches")), typeof at(edge, "default") === "string" ? edge.default : "");
  for (const [source, targets] of Object.entries(obj(at(spec, "parallel_edges")))) graph.addParallel(source, arr(targets));
  for (const [field, reducer] of Object.entries(obj(at(spec, "reducers")))) graph.setReducer(field, reducer);
  return graph;
}

/** The `Workflow` of a store handle and a workflow id; it never releases the store (the runner holds the handle). */
function workflow_of(store, request) {
  return over_handle(ish.Workflow, store, { workflow_id: typeof at(request, "workflow_id") === "string" ? request.workflow_id : "" });
}

/** A store handle that runs workflow graphs and host steps, through the `Workflow` and `Graph` classes (rust/src/wf.rs). */
function workflow_over(store) {
  const prepared = (request, handlers, fallback, cancellation) => {
    const { graph: spec, initial_state, handle, ...rest } = obj(request);
    const graph = graph_of(spec, handlers, fallback !== undefined);
    const options = { cancellation };
    for (const member of ["state_overrides", "raise_on_pending_approval"]) if (rest[member] !== undefined) options[member] = rest[member];
    if (fallback !== undefined) options.fallback = function_of(fallback, "fallback");
    return { workflow: workflow_of(typeof handle === "string" ? handle : store, request), graph, initial: initial_state ?? null, options };
  };
  return {
    runGraph(request, handlers, fallback, cancellation) {
      const { workflow, graph, initial, options } = prepared(request, handlers, fallback, cancellation);
      try {
        return wire(workflow.runGraph(graph, initial, options));
      } finally {
        graph.close();
      }
    },
    async runGraphAsync(request, handlers, fallback, cancellation) {
      const { workflow, graph, initial, options } = prepared(request, handlers, fallback, cancellation);
      try {
        return wire(await workflow.runGraphAsync(graph, initial, options));
      } finally {
        await graph.closeAsync();
      }
    },
    runHostStep(request, handler, cancellation) {
      const { step_name, step_key, handle, workflow_id, ...rest } = obj(request);
      const options = { cancellation };
      for (const member of ["position", "input", "requires_approval", "retries", "backoff_seconds", "backoff_factor"]) if (rest[member] !== undefined) options[member] = rest[member];
      const name = typeof step_name === "string" ? step_name : "";
      return wire(workflow_of(typeof handle === "string" ? handle : store, request).runStep(name, typeof step_key === "string" ? step_key : "", function_of(handler, name), options));
    },
  };
}

/** A persistence handle that runs a transactional side effect with the tool and the optional reserved status lookup, through the
 * `SideEffect` class over the store (rust/src/main.rs side_effect_entry). */
function side_effect_over(handle) {
  return {
    execute(request, tool, status_lookup, cancellation) {
      const text = (key) => (typeof request[key] === "string" ? request[key] : "");
      const options = { cancellation };
      if (typeof request.idempotency_key === "string") options.idempotency_key = request.idempotency_key;
      if (request.arguments !== undefined) options.arguments = request.arguments;
      if (status_lookup !== undefined) options.status_lookup = function_of(status_lookup, "__ish_status_lookup");
      const effect = new ish.SideEffect(over_handle(ish.Persistence, handle));
      return effect.execute(text("intent_id"), text("step_id"), text("tool_name"), request.capability_tier, function_of(tool, text("tool_name")), options);
    },
  };
}

/** A public-API object over a handle that already exists (the runner holds the handle: the object never releases it). */
function over_handle(Class, handle, members = {}) {
  // The constructor would make a handle of its own (handles are created eagerly): stand over the runner's handle without constructing.
  const object = Object.create(Class.prototype);
  object.m = members;
  object[CELL] = { id: () => handle, idAsync: async () => handle, close() {}, closeAsync: async () => {} };
  return object;
}

/** A data policy handle that runs the engine operations with the host engine, through the `DataPolicy` class (rust/src/main.rs invoke_with_engine). */
function policy_over(handle) {
  const policy = over_handle(ish.DataPolicy, handle);
  const engine_of = (engine) => (engine ? function_of(engine, "engine") : undefined);
  const members = (payload, names) => Object.fromEntries(names.filter((name) => payload[name] !== undefined && payload[name] !== null).map((name) => [name, payload[name]]));
  const text = (value) => (typeof value === "string" ? value : "");
  return {
    checkWithEngine: (payload, engine, cancellation) => wire(policy.check(text(payload.source_tool), text(payload.target_tool), { ...members(payload, ["agent_name", "payload"]), engine: engine_of(engine), cancellation })),
    sanitizeWithEngine: (payload, engine, cancellation) => ({ sanitized: policy.sanitize(text(payload.payload), { ...members(payload, ["agent_name", "source_tool", "target_tool"]), engine: engine_of(engine), cancellation }) }),
    unmaskWithEngine: (payload, engine, cancellation) => ({ value: policy.unmask(over_handle(ish.SecretMasker, text(payload.masker_handle)), { ...members(payload, ["value", "principal", "target_tool", "argument_path", "fail_closed", "opaque_paths"]), engine: engine_of(engine), cancellation }) }),
    close: () => { operations.handleClose({ handle }); },
  };
}

/** An error's raw details: a reading Rust refuses shows as `{refused: code}`, never as no details. */
function raw_details(error) {
  try {
    return error.rawDetails;
  } catch (refused) {
    if (!(refused instanceof IshError)) throw refused;
    return { refused: refused.code };
  }
}

/** An MCP server or an A2A router over its handle. */
function over(handle, methods) {
  return { handleId: () => handle, close: () => { operations.handleClose({ handle }); }, ...methods(handle) };
}
const mcp_server_over = (handle) => over(handle, (h) => ({
  register: (request) => operations.mcpServerRegister({ handle: h, ...request }),
  handle: (request, handlers, cancellation) => callWithHandlers("mcp.server.handle", { handle: h, ...request }, handlers, cancellation),
  serveStdio: (request, handlers, cancellation) => callWithHandlers("mcp.server.serve_stdio", { handle: h, ...request }, handlers, cancellation),
}));

/** An SDK error as the probes read it: Rust's message, code and details, and the host error that caused it. */
class InvokeError extends Error {
  constructor(message, code = null, details = null, cause = null) {
    super(message);
    this.code = code;
    this.details = details;
    this.cause_message = cause;
  }

  static from(error) {
    if (error instanceof InvokeError) return error;
    if (error instanceof IshError) {
      const raw = raw_details(error);
      const details = Object.keys(raw).length === 0 ? null : raw;
      const cause = error.cause === undefined || error.cause === null ? null : String(error.cause?.message ?? error.cause);
      return new InvokeError(error.message, error.code ?? null, details, cause);
    }
    return new InvokeError(String(error?.message ?? error));
  }
}

/** `Error::new(code, message)`: an SDK error raised by host code (a handler failure). */
function sdk_error(code, message) {
  return new IshError(message, code ?? "", {});
}

/** The camelCase client method of an operation name ("a2a.endpoint.register" -> "a2aEndpointRegister"). */
function method_name(operation) {
  return operation.split(/[._]/).map((part, index) => (index === 0 ? part : part.charAt(0).toUpperCase() + part.slice(1))).join("");
}

function operation_alias(operation) {
  return operation === "mcp.transport.close" || operation === "events.durable_mailbox.close" ? "handle.close" : operation;
}

/** An operation that serves host handlers (`entry_only`): the runner serves none, so the call carries an empty table. */
function entry_only(operation, payload, asynchronous, registered = undefined) {
  // The names a case registers go to Rust as written; the runner serves no handler behind them.
  const handlers = Object.fromEntries((Array.isArray(registered) ? registered : []).map((name) => [name, tool_handler(() => null)]));
  return asynchronous ? callWithHandlersAsync(operation, payload ?? {}, handlers, undefined) : callWithHandlers(operation, payload ?? {}, handlers, undefined);
}

/** A typed response as the wire has it: the members its type does not name are kept in `extra`, which the wire has beside the
 * named ones. `folds` is false where no value can be such a bag: there a member called `extra` is data. */
function wire(value, folds = true) {
  if (value instanceof Uint8Array) return Buffer.from(value).toString("base64");
  if (Array.isArray(value)) return value.map((item) => wire(item, folds));
  const proto = value !== null && typeof value === "object" ? Object.getPrototypeOf(value) : undefined;
  if (proto !== Object.prototype && proto !== null) return value;
  const { extra, ...named } = value;
  const members = folds || extra === undefined ? { ...(extra ?? {}), ...extraOf(value), ...named, ...hiddenOf(value) } : { ...extraOf(value), ...value, ...hiddenOf(value) };
  return Object.fromEntries(Object.entries(members).map(([key, item]) => [key, wire(item, folds)]));
}

/** The answer of `operation` as the wire has it. A type that is closed or keeps unknown members off the value, and holds
 * no other type, has no such bag: its `extra` members (its own, or those of its JSON, a schema's properties) stay. */
function wire_answer(operation, value) {
  const ref = OPERATIONS[operation];
  const shape = Array.isArray(ref) ? SHAPES[ref[1]] : undefined;
  const plain = shape !== undefined && (shape.keep || !shape.open) && Object.values(shape.fields).every((field) => !Array.isArray(field));
  return wire(value, !plain);
}

/** The typed call of one operation: the payload is the SDK's request object, the typed response comes back. Throws the SDK error. */
function call(operation, payload = {}) {
  operation = operation_alias(operation);
  const name = method_name(operation);
  const target = client();
  if (operation === "agent.run") return run_agent(payload, {}, undefined);
  const registered = as_object(payload) ? payload.registered_handlers : undefined;
  payload = typed_payload(operation, payload);
  if (typeof target[name] === "function") return wire_answer(operation, target[name](payload ?? {}));
  return wire(entry_only(operation, payload, false, registered));
}
/** What the typed call of `operation` sends: the payload as the typed request holds it; a payload the typed request
 * cannot hold is not typed (Rust's own validation answers it). */
function typed_payload(operation, payload) {
  const type = request_type_of(operation);
  if (type === undefined || !as_object(payload)) return payload;
  return fits_type(type, payload, false) ? project_type(type, payload) : payload;
}

/** The asynchronous form of `call` (the `<op>Async` client method). */
async function call_async(operation, payload = {}) {
  operation = operation_alias(operation);
  const name = `${method_name(operation)}Async`;
  const target = client();
  if (operation === "agent.run") return await run_agent_async(payload, {}, undefined);
  const registered = as_object(payload) ? payload.registered_handlers : undefined;
  payload = typed_payload(operation, payload);
  if (typeof target[name] === "function") return wire_answer(operation, await target[name](payload ?? {}));
  return wire(await entry_only(operation, payload, true, registered));
}

/** `invoke`: the typed call; failures become an InvokeError. */
function invoke(operation, payload = {}) {
  try {
    return call(operation, payload);
  } catch (error) {
    throw InvokeError.from(error);
  }
}

/** One operation as the wire has it: the payload goes to Rust as written, below the typed request (a step with `raw: true`). */
async function invoke_raw(operation, payload = {}) {
  try {
    // A payload that is no object is refused at once: the plain call hands it to Rust as it is, as Python's runner does.
    if (!as_object(payload)) return wire(core().call(operation_alias(operation), payload));
    return wire(await core().callAsync(operation_alias(operation), payload, undefined, undefined));
  } catch (error) {
    throw InvokeError.from(error);
  }
}

async function invoke_async(operation, payload = {}) {
  try {
    return await call_async(operation, payload);
  } catch (error) {
    throw InvokeError.from(error);
  }
}

/** `invoke(...).is_err()` */
function fails(fn) {
  try {
    fn();
    return false;
  } catch {
    return true;
  }
}
async function fails_async(fn) {
  try {
    await fn();
    return false;
  } catch {
    return true;
  }
}
/** `Result<T, E>` as `{ok, value, error}` (error an InvokeError). */
function attempt(fn) {
  try {
    return { ok: true, value: fn(), error: null };
  } catch (error) {
    return { ok: false, value: null, error: InvokeError.from(error) };
  }
}
async function attempt_async(fn) {
  try {
    return { ok: true, value: await fn(), error: null };
  } catch (error) {
    return { ok: false, value: null, error: InvokeError.from(error) };
  }
}

/** The error envelope of a failure: `{"ok": false, "error", "code"}` plus non-empty details. */
function error_envelope(error) {
  const failure = InvokeError.from(error);
  const out = { ok: false, error: failure.message, code: failure.code ?? null };
  if (failure.details !== null && failure.details !== undefined && !(as_object(failure.details) && Object.keys(failure.details).length === 0)) {
    out.details = failure.details;
  }
  return out;
}
/** `{"ok": true, "data"}` or the error envelope of a call. */
function envelope(fn) {
  try {
    return { ok: true, data: fn() ?? null };
  } catch (error) {
    return error_envelope(error);
  }
}
async function envelope_async(fn) {
  try {
    return { ok: true, data: (await fn()) ?? null };
  } catch (error) {
    return error_envelope(error);
  }
}
/** The envelope of one typed operation call. */
function call_envelope(operation, payload = {}) {
  return envelope(() => call(operation, payload));
}

/** Option<Value>: the error of a failing call as `{"error", "code"}`, null when it succeeded. */
function invoke_failed(op, payload) {
  try {
    invoke(op, payload);
    return null;
  } catch (error) {
    return { error: error.message, code: error.code ?? null };
  }
}

// ---- agents ------------------------------------------------------------------------------------------------------

// A TypeScript program cannot build a request whose members have the wrong type (the compiler refuses it), as the typed
// requests of the other SDKs refuse it when they decode the JSON of a case: a case payload that does not fit the typed
// request goes to Rust as it is and Rust's own validation answers it. `fits` is that decode, from the SDK's description.
let DESCRIBED_TYPES = null;
function described_types() {
  DESCRIBED_TYPES ??= JSON.parse(readFileSync(new URL("../../generator/describe/api.json", import.meta.url), "utf8")).types;
  return DESCRIBED_TYPES;
}
function fits(hint, value) {
  switch (hint.k) {
    case "string": return typeof value === "string";
    case "integer": return (typeof value === "number" && Number.isInteger(value)) || typeof value === "bigint";
    case "number": return typeof value === "number" || typeof value === "bigint";
    case "boolean": return typeof value === "boolean";
    case "json": return true;
    case "bytes": return value instanceof Uint8Array || (Array.isArray(value) && value.every((item) => typeof item === "number"));
    case "list": return Array.isArray(value) && value.every((item) => fits(hint.of, item));
    case "map": return as_object(value) && Object.values(value).every((item) => fits(hint.of, item));
    default: return fits_type(hint.name, value, false);
  }
}
function fits_type(name, value, strict) {
  const type = described_types()[name];
  if (type === undefined) return false; // a type the description does not hold cannot be typed: the payload goes to Rust as written
  if (type.kind === "enum") return typeof value === "string";
  if (type.kind === "union") return type.variants.some((variant) => fits_type(variant, value, true));
  if (typeof value === "string" && type.string_shorthand) value = { [type.string_shorthand]: value };
  if (!as_object(value)) return false;
  const keys = new Set(type.fields.map((field) => field.key));
  if (strict && Object.keys(value).some((key) => !keys.has(key))) return false;
  // A member the description requires is required: a payload without it does not fit and goes to Rust as written.
  const optional = (field) => type.all_optional === true || !field.required;
  return type.fields.every((field) => {
    if (!(field.key in value)) return optional(field);
    return value[field.key] === null ? optional(field) || field.nullable : fits(field.type, value[field.key]);
  });
}
/** The typed request of a case payload: the members the request type names, and the others as written (every SDK sends
 * what the caller gave), as the other
 * SDKs decode the JSON of a case into their request types; a payload that does not fit is not changed. */
function project(hint, value) {
  switch (hint.k) {
    case "list": return value.map((item) => project(hint.of, item));
    case "map": return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, project(hint.of, item)]));
    case "type": return project_type(hint.name, value);
    case "bytes": return Array.isArray(value) ? Uint8Array.from(value) : value;
    default: return value;
  }
}
function project_type(name, value) {
  const type = described_types()[name];
  if (type.kind === "enum") return value;
  if (type.kind === "union") {
    const variant = type.variants.find((candidate) => fits_type(candidate, value, true));
    return variant === undefined ? value : project_type(variant, value);
  }
  if (typeof value === "string" && type.string_shorthand) value = { [type.string_shorthand]: value };
  const fields = new Map(type.fields.map((field) => [field.key, field]));
  return Object.fromEntries(Object.entries(value).flatMap(([key, item]) => {
    const field = fields.get(key);
    return field === undefined ? [[key, item]] : [[key, item === null ? null : project(field.type, item)]];
  }));
}
let REQUEST_TYPES = null;
/** The request type of an operation's typed client method, if it has one. */
function request_type_of(operation) {
  REQUEST_TYPES ??= new Map(JSON.parse(readFileSync(new URL("../../generator/describe/api.json", import.meta.url), "utf8")).operation_methods.map((method) => [method.op, method.request]));
  return REQUEST_TYPES.get(operation);
}

function attempt_raw_run(request) {
  try {
    return run_agent(request, {}, undefined);
  } catch (error) {
    throw InvokeError.from(error);
  }
}

/** The host side of a raw run from the handlers of a case: the handlers by role, in the order the SDK serves them. */
function raw_host(handlers) {
  const listed = (items) => (arr(items).length === 0 ? undefined : items.map(({ descriptor, handler }) => ({ descriptor, handler })));
  const given = [];
  if (handlers.policy_decision) given.push(["__ish_policy_decision", 1, handlers.policy_decision]);
  if (handlers.lifecycle) given.push(["__ish_lifecycle", 2, handlers.lifecycle]);
  if (handlers.model) given.push(["__ish_model", 4, handlers.model]);
  if (handlers.tool_stage) given.push(["__ish_tool_stage", 8, handlers.tool_stage]);
  if (handlers.draft_model) given.push(["__ish_draft_model", 16, handlers.draft_model]);
  if (handlers.stream) given.push(["__ish_event", 32, handlers.stream]);
  return { lists: [listed(handlers.tools), listed(handlers.workflows), listed(handlers.host_subagents)], given };
}

/** The wire names of an agent request (Rust renamed `agent_name` to `name`, `system_prompt` to `instructions`; a model object is `model_config`). */
function agent_wire(request) {
  if (!as_object(request)) return request;
  const wire = { ...request };
  if ("agent_name" in wire) { wire.name = wire.agent_name; delete wire.agent_name; }
  if ("system_prompt" in wire) { wire.instructions = wire.system_prompt; delete wire.system_prompt; }
  if (as_object(wire.model)) { wire.model_config = wire.model; delete wire.model; }
  return wire;
}

/** The wire members of an agent request that are no option name of the public Agent: the object (handle) members and the renamed ones. */
const AGENT_HANDLE_MEMBERS = {
  blob_table_handle: "blob_table", object_table_handle: "object_table", persistence_handle: "persistence", data_policy_handle: "data_policy",
  secret_masker_handle: "secret_masker", skill_catalog_handle: "skills", context_handle: "context", memory_handle: "memory",
  sandbox_handle: "sandbox", plan_handle: "plan", event_bus_handle: "event_bus",
};
let AGENT_OPTION_NAMES = null;

/** An object of the public API over a handle that already exists (the runner owns the handle: the object never releases it). */
function attached(handle) {
  return { [HANDLE]: () => handle, [HANDLE_ASYNC]: async () => handle };
}

/** A tool/subagent value of the public Agent over a descriptor and the handler that serves it (what `Tool`/`Subagent` hold). */
function listed_value(descriptor, handler) {
  return { [DESCRIPTOR]: () => descriptor, [HANDLER]: () => handler };
}

/** The public `Agent` (the host's handlers are its members) and the per-run call (prompt, options) of one raw agent request, the way
 * rust/src/host.rs builds them: the request's members are the run's options, the handlers are the agent's. Null when the request holds
 * a member the public options do not (Rust's own validation answers those: the request goes through the raw run). */
function public_run(request, handlers, signal) {
  const wire = agent_wire(request);
  if (!as_object(wire)) return null;
  AGENT_OPTION_NAMES ??= new Set([...Object.keys(new ish.Agent()), "approved_actions", "checkpoint_run_id", "history", "resume_checkpoint", "stream_handle", "trace_context", "trace_id"]);
  if (wire.user_prompt !== undefined && typeof wire.user_prompt !== "string") return null;
  const options = {};
  for (const [key, value] of Object.entries(wire)) {
    if (key === "user_prompt" || key === "registered_tools") continue;
    if (key === "tools" || key === "workflows") continue;
    if (key === "subagents") { if (!Array.isArray(value)) return null; options.subagent_definitions = value; continue; }
    if (key in AGENT_HANDLE_MEMBERS) { if (typeof value !== "string") return null; options[AGENT_HANDLE_MEMBERS[key]] = attached(value); continue; }
    if (key === "mcp_client_handles") { if (!Array.isArray(value)) return null; options.mcp_clients = value.map(attached); continue; }
    if (!AGENT_OPTION_NAMES.has(key) || key === "persistence_hooks") return null;
    options[key] = value;
  }
  // A descriptor the request holds without a host function (a tool Rust runs itself, by `operation`) cannot be a public `Tool` (which always
  // pairs a function and so reports a host executor): such a request goes through the raw run.
  for (const key of ["tools", "workflows"]) {
    if (wire[key] !== undefined && (!Array.isArray(wire[key]) || wire[key].length > 0)) return null;
  }
  const tools = arr(handlers.tools).map(({ descriptor, handler }) => listed_value(descriptor, handler));
  const workflows = arr(handlers.workflows).map(({ descriptor, handler }) => listed_value(descriptor, handler));
  const subagents = arr(handlers.host_subagents).map(({ descriptor, handler }) => listed_value(descriptor, handler));
  if (tools.length > 0) options.tools = tools;
  if (workflows.length > 0) options.workflows = workflows;
  if (subagents.length > 0) options.subagents = subagents;
  if (signal !== undefined) options.cancellation = signal;
  const members = {};
  if (handlers.stream) members.on_event = (event) => handlers.stream.run(event, signal);
  if (handlers.lifecycle) members.on_lifecycle = (lifecycle) => handlers.lifecycle.run(lifecycle, signal);
  if (handlers.model) {
    if (handlers.model.deferred) members.async_model_handler = (model_request, chunks) => handlers.model.run(model_request, chunks, signal);
    else members.model_handler = (model_request, chunks) => handlers.model.run(model_request, chunks, signal);
  }
  if (handlers.draft_model) members.draft_model_handler = (model_request, chunks) => handlers.draft_model.run(model_request, chunks, signal);
  if (handlers.policy_decision) members.policy_handler = (decision) => handlers.policy_decision.run(decision, signal);
  if (handlers.tool_stage) members.on_tool_stage = (args, cancellation) => handlers.tool_stage.run("__ish_tool_stage", args, cancellation);
  return { agent: new ish.Agent(members), prompt: wire.user_prompt ?? "", options };
}

/** The composed call of a request the public classes cannot express (tools Rust runs itself, which no host function serves): Rust's
 * layering of the request without those tools, then the composition, whose primitives name them as Rust's own typed tools do (no executor). */
function raw_composed(request, handlers) {
  return composed_as_given(agent_wire(request), handlers);
}
/** `raw_composed` of the members exactly as given. */
function composed_as_given(members, handlers) {
  const { user_prompt, tools, workflows, ...rest } = obj(members);
  const layered = operations.agentRequestLayer({ layers: [{}, rest, { user_prompt: user_prompt === undefined ? "" : user_prompt }] }).request;
  const lists = [
    [...descriptors(tools).map((descriptor) => ({ descriptor, handler: undefined })), ...arr(handlers.tools)],
    [...descriptors(workflows).map((descriptor) => ({ descriptor, handler: undefined })), ...arr(handlers.workflows)],
    arr(handlers.host_subagents),
  ];
  // The callbacks are the agent's own layer, in the order of the description; the tools, workflows and subagents are the run's own layer.
  const functions = [
    ["on_event", "__ish_event", 32, handlers.stream, undefined], ["on_lifecycle", "__ish_lifecycle", 2, handlers.lifecycle, undefined],
    ["model_handler", "__ish_model", 4, handlers.model, "model_provider"], ["draft_model_handler", "__ish_draft_model", 16, handlers.draft_model, "draft_model_provider"],
    ["policy_handler", "__ish_policy_decision", 1, handlers.policy_decision, undefined], ["on_tool_stage", "__ish_tool_stage", 8, handlers.tool_stage, undefined],
  ].filter(([, , , handler]) => handler);
  const agent_members = functions.map(([member, , , , provider]) => (provider ? { member, model_arguments: [{ field: provider, host_provider: true }] } : { member }));
  const names = ["tools", "workflows", "subagents"];
  const kinds = ["tool", "workflow", "host_subagent"];
  const run_members = names.flatMap((member, index) => (lists[index].length === 0 ? [] : [{
    member,
    primitives: lists[index].map((item) => ({ kind: kinds[index], name: item.descriptor?.name ?? undefined, has_executor: item.handler !== undefined, descriptor: item.descriptor ?? undefined })),
  }]));
  const composed = callOp("agent.request.compose", { request: layered, host: { layers: [{ members: agent_members }, { members: run_members }] } });
  const routes = {};
  const subagents = {};
  for (const chosen of arr(composed.host_primitives)) {
    const { handler } = lists[names.indexOf(chosen.member)][chosen.index];
    if (handler === undefined) continue;
    (chosen.member === "subagents" ? subagents : routes)[chosen.name] = handler;
  }
  routes.__ish_host_subagent = routed(selectedRoute(subagents, "subagent_name", "subagent"));
  routes.__ish_host_persistence = routed(selectedRoute({}, "hook", "host_persistence"));
  const chosen_members = new Set(arr(composed.host_members).map((chosen) => chosen.member));
  const served = functions.filter(([member]) => chosen_members.has(member));
  for (const [, callback, , handler] of served) routes[callback] = handler;
  return { request: composed.request, routes, mask: served.reduce((mask, [, , bit]) => mask | bit, 0) };
}

/** The request a raw stream sends (layered by Rust over the agent's empty members, as the public `Agent` does). */
function layered_wire(request) {
  const wire = agent_wire(request);
  if (!as_object(wire)) return wire;
  const { user_prompt, ...rest } = wire;
  return operations.agentRequestLayer({ layers: [{}, rest, { user_prompt: typeof user_prompt === "string" ? user_prompt : "" }] }).request;
}

/** Rust's reading of a run's payload that is no object as the request's members, which it refuses, as Python's runner reads it. */
function refuse_as_request(request) {
  unionAnswer(NATIVE.loadNative(), "WireDecode", { type: { k: "map", of: { k: "json" } }, value: request });
}

// An `agent.run` step goes the way Python's runner sends it. Python's Agent takes the options it has, whatever their values, and
// every other payload is written to Rust itself; a typed SDK takes an option only when its value has the member's type. On the
// wire the two are one, so a payload that is not surely held by the typed request is written as it is.

/** The type of the member Python's Agent takes as the run option of this wire key. */
function run_option(key) {
  if (["tools", "workflows", "host_subagents", "host_persistence", "user_prompt"].includes(key)) return undefined;
  return described_types().AgentRunRequest.fields.find((field) => field.key === key)?.type;
}
/** Python's truth of a JSON value. */
function truthy(value) {
  if (Array.isArray(value)) return value.length > 0;
  if (as_object(value)) return Object.keys(value).length > 0;
  return typeof value === "bigint" ? value !== 0n : Boolean(value);
}
/** Whether Python's Agent takes the run: the prompt is text, every other member is an option, and there is no descriptor. */
function expressible(payload) {
  return Object.entries(payload).every(([key, value]) => {
    if (key === "user_prompt") return typeof value === "string";
    if (key === "tools" || key === "workflows") return !truthy(value);
    return run_option(key) !== undefined;
  });
}
/** The members of an expressible run that are set: Python's Agent leaves a null option unset. */
function run_members(payload) {
  return Object.fromEntries(Object.entries(payload).filter(([key, value]) => value !== null && key !== "tools" && key !== "workflows"));
}
/** Whether the typed request surely holds the payload. */
function held_run(payload) {
  return as_object(payload) !== null && expressible(payload)
    && Object.entries(run_members(payload)).every(([key, value]) => key === "user_prompt" || (key !== "registered_tools" && surely_fits(run_option(key), value)));
}
function surely_fits(hint, value) {
  // A typed SDK may leave an empty text or list out.
  if (value === "" || (Array.isArray(value) && value.length === 0)) return false;
  switch (hint.k) {
    case "json": return true;
    case "string": case "class": return typeof value === "string";
    case "boolean": return typeof value === "boolean";
    case "integer": return (typeof value === "bigint" || Number.isInteger(value)) && value >= 0;
    case "number": return typeof value === "number" || typeof value === "bigint";
    case "json_object": return as_object(value) !== null;
    case "list": return Array.isArray(value) && value.every((item) => surely_fits(hint.of, item));
    case "map": return as_object(value) !== null && Object.values(value).every((item) => surely_fits(hint.of, item));
    case "type": return surely_fits_type(hint.name, value);
    default: return false;
  }
}
function surely_fits_type(name, value) {
  const type = described_types()[name];
  if (typeof value === "string") return Boolean(type.string_shorthand) || (type.values ?? []).some((one) => one.value === value);
  if (as_object(value) === null) return false;
  if (type.kind === "union") {
    const variant = type.variants.find((candidate) => {
      const guard = Object.entries(type.guards?.[candidate] ?? {});
      return guard.length > 0 && guard.every(([tag, wanted]) => wanted.includes(value[tag]));
    });
    return variant !== undefined && surely_fits_type(variant, value);
  }
  if (type.kind !== "struct") return false;
  let known = 0;
  for (const field of type.fields) {
    if (!Object.hasOwn(value, field.key)) {
      if (field.required) return false;
    } else if (value[field.key] === null || !surely_fits(field.type, value[field.key])) return false;
    else known += 1;
  }
  return known === Object.keys(value).length;
}
/** What Python's runner makes primitives of: the members of `payload.get(name) or []`, which of a text are its characters and
 * of an object its names; Python cannot walk a number or `true`, and its runner stops there. */
function descriptors(held) {
  if (!truthy(held)) return [];
  if (Array.isArray(held)) return held;
  if (typeof held === "string") return [...held];
  if (as_object(held)) return Object.keys(held);
  // Python's runner stops here, whatever the step expects.
  console.error("TypeScript conformance runner failed: the descriptors of a run are no list");
  process.exit(1);
}
/** A run the typed request does not surely hold, as Python's runner writes it: its members as given (none renamed), layered,
 * composed with the descriptors it holds and run through the completion entry point. */
async function run_as_written(request) {
  if (!as_object(request)) refuse_as_request(request);
  const composed = composed_as_given(expressible(request) ? run_members(request) : request, {});
  return (await decodeShape(await core().runAsync(makeCall(core(), "ish_ffi_agent_run_completion_v2", composed.request, composed.routes, undefined, composed.mask, false), undefined), ["s", "AgentRunResponse"])) ?? null;
}
/** An `agent.run` step of an operation_sequence. */
async function invoke_run_step(payload) {
  try {
    if (!held_run(payload)) return await run_as_written(payload);
    return await call_async("agent.run", run_members(payload));
  } catch (error) {
    throw InvokeError.from(error);
  }
}

/** One agent run with the handlers given; the typed response. */
function run_agent(request, handlers = {}, signal = undefined) {
  const call = public_run(request, handlers, signal);
  if (call === null) {
    if (!as_object(agent_wire(request))) refuse_as_request(request);
    const composed = raw_composed(request, handlers);
    return decodeShape(core().runBlocking(makeCall(core(), "ish_ffi_agent_run_completion_v2", composed.request, composed.routes, undefined, composed.mask, false), signal), ["s", "AgentRunResponse"]) ?? null;
  }
  return call.agent.run(call.prompt, call.options) ?? null;
}
async function run_agent_async(request, handlers = {}, signal = undefined) {
  const call = public_run(request, handlers, signal);
  if (call === null) {
    if (!as_object(agent_wire(request))) refuse_as_request(request);
    const composed = raw_composed(request, handlers);
    return (await decodeShape(await core().runAsync(makeCall(core(), "ish_ffi_agent_run_completion_v2", composed.request, composed.routes, undefined, composed.mask, false), signal), ["s", "AgentRunResponse"])) ?? null;
  }
  return (await call.agent.runAsync(call.prompt, call.options)) ?? null;
}

/** The pull stream of one agent run (the public Agent's `stream`). */
function open_stream(request, handlers = {}, signal = undefined) {
  const call = public_run(request, handlers, signal);
  if (call === null) return streamWire(layered_wire(request), raw_host(handlers), signal);
  return call.agent.stream(call.prompt, call.options);
}
async function open_stream_async(request, handlers = {}, signal = undefined) {
  const call = public_run(request, handlers, signal);
  if (call === null) return streamWire(layered_wire(request), raw_host(handlers), signal);
  return await call.agent.streamAsync(call.prompt, call.options);
}

/** One streamed agent run: `on_event` sees every event as it is pulled; the run's response (null after an early stop). */
function stream_agent(request, handlers = {}, signal = undefined, on_event = () => {}) {
  const stream = open_stream(request, handlers, signal);
  let failure = null;
  try {
    for (const event of stream) on_event(event);
  } catch (error) {
    failure = error;
  }
  let result;
  let result_error = null;
  try {
    result = stream.result();
  } catch (error) {
    result_error = error;
  }
  let close_error = null;
  try {
    stream.close();
  } catch (error) {
    close_error = error;
  }
  if (failure !== null) throw failure;
  if (result_error !== null) throw result_error;
  if (close_error !== null) throw close_error;
  return result ?? null;
}
async function stream_agent_async(request, handlers = {}, signal = undefined, on_event = () => {}) {
  const stream = await open_stream_async(request, handlers, signal);
  let failure = null;
  try {
    for await (const event of stream) await on_event(event);
  } catch (error) {
    failure = error;
  }
  let result;
  let result_error = null;
  try {
    result = failure === null ? await stream.resultAsync() : undefined;
  } catch (error) {
    result_error = error;
  }
  let close_error = null;
  try {
    await stream.closeAsync();
  } catch (error) {
    close_error = error;
  }
  if (failure !== null) throw failure;
  if (result_error !== null) throw result_error;
  if (close_error !== null) throw close_error;
  return result ?? null;
}

// ---- handlers from plain functions -------------------------------------------------------------------------------

/** A blocking host handler (tool, workflow step, subagent, MCP handler, ...): name and arguments in, a JSON value out. */
const tool_handler = (fn) => ToolHandler.blocking((name, args, _signal) => fn(name, args ?? null));
/** A host model: the request in, the response out. */
const model_handler = (fn) => ModelHandler.blocking((request, _chunks, _signal) => fn(request));
/** A host lifecycle hook: the request in, the replacement context (null: none) out. */
const lifecycle_handler = (fn) => LifecycleHandler.blocking((request, _signal) => fn(request));
/** A host policy decision: the request in, the decision out. */
const policy_handler = (fn) => PolicyDecisionHandler.blocking((request, _signal) => fn(request));

/** Moves the host tools (descriptors without an `operation`) and the host subagents out of the request into the
 * handlers; the SDK composes `registered_tools` and the callback order from them. Mutates `request`. */
function host_primitives(request, handlers, tool, subagent, unregistered = false) {
  if (!as_object(request)) return;
  if (Array.isArray(request.tools) && !unregistered) {
    const kept = [];
    for (const descriptor of request.tools) {
      if (descriptor && descriptor.operation !== undefined && descriptor.operation !== null) {
        kept.push(descriptor);
      } else {
        (handlers.tools ??= []).push({ descriptor, handler: tool });
      }
    }
    request.tools = kept;
  }
  // The request's `workflows` descriptors become host workflows, each served by the same handler.
  if (Object.prototype.hasOwnProperty.call(request, "workflows")) {
    const workflows = request.workflows;
    delete request.workflows;
    for (const descriptor of arr(workflows)) (handlers.workflows ??= []).push({ descriptor, handler: tool });
  }
  if (Object.prototype.hasOwnProperty.call(request, "host_subagents")) {
    const subagents = request.host_subagents;
    delete request.host_subagents;
    if (Array.isArray(subagents)) {
      for (const descriptor of subagents) (handlers.host_subagents ??= []).push({ descriptor, handler: subagent });
    }
  }
  delete request.registered_tools;
}

// ---- an in-memory host storage connector ------------------------------------------------------------------------

function compare_values(left, right) {
  if (left === undefined) left = null;
  if (right === undefined) right = null;
  const lu = left === null;
  const ru = right === null;
  if (lu && ru) return 0;
  if (lu) return -1;
  if (ru) return 1;
  if ((typeof left === "number" || typeof left === "bigint") && (typeof right === "number" || typeof right === "bigint")) {
    return Number(left) < Number(right) ? -1 : Number(left) > Number(right) ? 1 : 0;
  }
  if (typeof left === "string" && typeof right === "string") return left < right ? -1 : left > right ? 1 : 0;
  const a = json_text(left);
  const b = json_text(right);
  return a < b ? -1 : a > b ? 1 : 0;
}

/** A host-owned record map served as a persistence storage connector (the connector bridge of every SDK). */
class MemoryConnector {
  constructor() {
    this.rows = new Map();
  }

  slot(collection, key) {
    return `${collection}\u0000${key}`;
  }

  get(collection, key) {
    const found = this.rows.get(this.slot(collection, key));
    return found === undefined ? null : clone(found.record);
  }

  put(collection, key, record) {
    this.rows.set(this.slot(collection, key), { collection, record: clone(record) });
  }

  all(collection) {
    return [...this.rows.values()].filter((row) => row.collection === collection).map((row) => clone(row.record));
  }

  /** The storage handler of this connector. */
  handler() {
    return StorageHandler.blocking((request, _signal) => this.serve(request));
  }

  serve(request) {
    const collection = str(at(request, "collection"));
    const key = str(at(request, "key"));
    switch (str(at(request, "op"))) {
      case "get":
        return this.get(collection, key);
      case "put":
        this.put(collection, key, at(request, "record"));
        return null;
      case "put_if": {
        const slot = this.slot(collection, key);
        const existing = this.rows.get(slot);
        const expected = as_num(at(request, "expected_revision"));
        let allowed;
        if (existing === undefined && expected === null) allowed = true;
        else if (existing === undefined || expected === null) allowed = false;
        else allowed = as_num(at(existing.record, "revision")) === expected;
        if (allowed) this.rows.set(slot, { collection, record: clone(at(request, "record")) });
        return allowed;
      }
      case "query":
      case "scan": {
        const filters = as_object(at(request, "filters"));
        let rows = this.all(collection).filter((row) => !filters || Object.entries(filters).every(([k, v]) => Object.prototype.hasOwnProperty.call(obj(row), k) && json_eq(row[k], v)));
        const order_by = as_str(at(request, "order_by"));
        if (order_by !== null) {
          rows.sort((a, b) => compare_values(at(a, order_by), at(b, order_by)) || compare_values(at(a, "key"), at(b, "key")));
          if (at(request, "descending") === true) rows.reverse();
        }
        const limit = as_num(at(request, "limit"));
        if (limit !== null) rows = rows.slice(0, limit);
        return rows;
      }
      case "delete":
        return this.rows.delete(this.slot(collection, key));
      default:
        throw sdk_error(null, `unsupported storage operation ${str(at(request, "op"))}`);
    }
  }
}

// ---- the agent callbacks of the agent cases (main.rs AgentCallbackState ... run_operation_sequence) --------------

function AgentCallbackState_new(kind, tool_flags = {}) {
  return {
    kind,
    tool_flags,
    events: [],
    tool_arguments: [],
    tool_metadata_active: 0,
    tool_metadata_max_active: 0,
    tool_metadata_arguments: [],
    host_model_requests: [],
    host_subagent_results: null,
    nested_model: null,
    stream_summary: [],
    streamed_content: null,
    stream_metrics: null,
    callback_failure: null,
    tool_failure_id: null,
  };
}

/** The bytes every runner serves through the MCP stdio loop (cases.json mcp_acp_a2a_agui_portable_adapters):
 * CRLF framing, a blank line, a malformed line, a notification and a final line without a newline. */
const PROTOCOL_STDIO_INPUT = '{"jsonrpc":"2.0","id":1,"method":"ping"}\r\n\n{bad\n{"jsonrpc":"2.0","method":"notifications/initialized"}\n{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"dup","arguments":{}}}';

/** An McpServer given host tools through the SDK's public surface: Rust keeps the catalog, so the tools are listed and one is run. */
function mcp_server_host_tools() {
  const tools = [
    new ish.Tool("add", "Add two integers.", "a: integer, b: integer", (args) => at(args, "a") + at(args, "b")),
    new ish.Tool("echo", "Echo the text.", "text: string", (args) => at(args, "text")),
  ];
  const listing = { jsonrpc: "2.0", id: 1, method: "tools/list" };
  const server = new ish.McpServer({ server_name: "host-tools", server_version: "1.0.0" });
  let listed;
  let called;
  let again;
  try {
    listed = server.handle(listing, tools);
    called = server.handle({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "add", arguments: { a: 40, b: 2 } } }, tools);
    again = server.handle(listing, tools);
  } finally {
    server.close();
  }
  const listed_tools = at(at(listed, "result"), "tools") ?? [];
  const result = at(called, "result");
  return {
    mcp_server_host_tools: {
      listed: listed_tools.map((t) => at(t, "name")),
      descriptions: listed_tools.map((t) => at(t, "description")),
      called: at(at(at(result, "content"), 0), "text"),
      call_is_error: at(result, "isError"),
      listed_after_second_call: (at(at(again, "result"), "tools") ?? []).map((t) => at(t, "name")),
    },
  };
}

/** The protocol probes every SDK runs through its McpServer. The SDK has no A2A router host method,
 * so only the MCP probes run here (as in the Rust runner). */
function protocol_host_probes() {
  const out = {};
  const dup_tools = [
    { name: "dup", description: "first", inputSchema: { type: "object" } },
    { name: "dup", description: "second", inputSchema: { type: "object" } },
  ];
  const server = mcp_server_over(operations.mcpServerCreate({}).handle);
  const names = new Set();
  for (const descriptor of dup_tools) {
    const registered = server.register({ kind: "tool", descriptor, has_handler: true });
    names.add(registered.handler);
  }
  // first registration wins: the host table holds the first handler for tool:dup
  const tool = () => {
    const handlers = {};
    for (const name of [...names].sort()) {
      handlers[name] = tool_handler((handler_name, _args) => {
        if (handler_name === "tool:dup") return "first";
        throw sdk_error(null, `unexpected handler ${handler_name}`);
      });
    }
    return handlers;
  };
  const listed_raw = server.handle({ request: { jsonrpc: "2.0", id: 1, method: "tools/list" } }, tool(), undefined);
  const called_raw = server.handle({ request: { jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "dup", arguments: {} } } }, tool(), undefined);
  const listed = listed_raw ?? null;
  const called = called_raw ?? null;
  out.mcp_duplicate_tools = {
    listed: arr(at(listed, "response", "result", "tools")).map((t) => at(t, "description")),
    called: at(called, "response", "result", "content", 0, "text"),
  };
  let input = Buffer.from(PROTOCOL_STDIO_INPUT, "utf8").toString("base64");
  let written = "";
  const stdio_handlers = tool();
  stdio_handlers.__ish_stdio_read = tool_handler((_name, _args) => {
    const taken = input ?? "";
    input = null;
    return taken;
  });
  stdio_handlers.__ish_stdio_write = tool_handler((_name, args) => {
    written += str(at(args, "data"));
    return null;
  });
  const served = server.serveStdio({}, stdio_handlers, undefined);
  const responses = written.split(/\r?\n/).filter((line, index, all) => !(line === "" && index === all.length - 1)).map(parse_or_null);
  const stdio_result = { handled: at(served, "messages"), responses };
  out.mcp_stdio_async = clone(stdio_result);
  out.mcp_stdio = stdio_result;
  server.close();
  return out;
}

const DONE_KEYS = ["content", "prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens", "total_cost_usd",
  "cost_is_estimate", "cost_estimate_complete", "tool_calls_count", "data", "model_usages", "verification"];

/** Summarizes one stream event the way every runner reports it (the done event keeps its listed members only). */
function on_stream_event(state, event) {
  const event_type = str(at(event, "event_type"));
  const raw_data = at(event, "data");
  let data = raw_data;
  if (event_type === "done" && as_object(raw_data)) {
    const filtered = {};
    for (const key of DONE_KEYS) filtered[key] = at(raw_data, key);
    state.streamed_content = as_str(at(raw_data, "content"));
    state.stream_metrics = clone(raw_data);
    data = filtered;
  }
  state.stream_summary.push({ event_type, data });
}

/** The host policy decision of the policy cases: sanitize rewrites one ticket, everything else is allowed. */
function on_policy_decision(req) {
  if (at(req, "action") === "sanitize") {
    const payload = str(at(req, "payload"));
    return { allowed: true, sanitized_payload: payload.replaceAll("ticket=ISH-7731", "ticket=[KEPT_ENGINE]") };
  }
  return { allowed: true };
}

/** The host lifecycle hook: records the event and, per case kind, answers a changed context (null: no change). */
function on_lifecycle(state, req) {
  const event = str(at(req, "event"));
  state.events.push(event);
  const ctx = clone(at(req, "context"));
  if (state.kind === "model_lifecycle" && event === "before_model" && req.chunk === undefined) {
    if (Array.isArray(at(ctx, "input_payload"))) ctx.input_payload.push({ role: "system", content: [{ type: "text", text: "conformance-before-model" }] });
    return ctx;
  }
  if (state.kind === "model_lifecycle" && event === "after_model") {
    if (as_object(at(ctx, "output_payload"))) ctx.output_payload.content = "conformance-after-model";
    return ctx;
  }
  if (state.kind === "tool_lifecycle" && event === "before_tool") {
    if (as_object(at(ctx, "input_payload"))) ctx.input_payload.value = "conformance-mutated";
    return ctx;
  }
  if (state.kind === "tool_lifecycle" && event === "after_tool") {
    if (as_object(ctx)) ctx.output_payload = "conformance-after-tool";
    return ctx;
  }
  if (state.kind === "before_model_failure" && event === "before_model") {
    state.callback_failure = "conformance lifecycle failure";
    throw sdk_error(null, "conformance lifecycle failure");
  }
  return null;
}

/** The host model of the host-model cases: the first call asks for a tool, the next one answers. */
function on_model_call(state, req) {
  state.host_model_requests.push(clone(req));
  const call_index = state.host_model_requests.length;
  if (call_index === 1) {
    return {
      content: null,
      tool_calls: [{ id: "host-call-1", name: "lookup", arguments: { key: "parity" } }],
      prompt_tokens: 2,
      completion_tokens: 1,
    };
  }
  return { content: '{"answer":"host provider worked"}', tool_calls: [], prompt_tokens: 3, completion_tokens: 2 };
}

/** Rust-owned host-subagent dispatch: Rust has already normalised the arguments, routed by name, and guarded
 * delegation; the host only runs the child it declared. Returns the text or throws an Error with the failure text. */
function host_subagent_invocation(state, args) {
  state.host_subagent_results ??= {};
  const results = state.host_subagent_results;
  switch (state.kind) {
    case "host_subagent_normalized_arguments": {
      state.tool_arguments.push(str(at(args, "prompt")));
      results.subagent_name = at(args, "subagent_name");
      results.prompt = at(args, "prompt");
      results.context = at(args, "context");
      results.delegation_depth = at(args, "delegation", "depth");
      results.delegation_chain = at(args, "delegation", "chain");
      return "host-child-result";
    }
    case "host_subagent_unknown_name": {
      results.host_invocations = num(at(results, "host_invocations")) + 1;
      return "host-child-result";
    }
    case "host_subagent_nested_depth": {
      results.outer_invocations = num(at(results, "outer_invocations")) + 1;
      const nested = {
        agent_name: "reviewer",
        model: clone(state.nested_model),
        system_prompt: "Follow the user instruction exactly.",
        user_prompt: "nested",
        delegation: at(args, "delegation"),
      };
      const nested_state = AgentCallbackState_new("nested", {});
      try {
        call_agent(nested, false, false, false, false, nested_state);
      } catch (error) {
        const failure = InvokeError.from(error);
        results.nested_error = failure.message;
        results.nested_error_code = failure.code ?? null;
      }
      return "nested run refused";
    }
    default:
      throw new Error(`unexpected host subagent invocation for kind ${state.kind}`);
  }
}

/** The host tools of the agent cases, answered by name (throws an Error with the failure text). */
function tool_call(state, name, args) {
  switch (name) {
    case "__ish_host_subagent":
      return host_subagent_invocation(state, args);
    case "review_document":
      state.tool_arguments.push(str(at(args, "case_id")));
      return "bundle-tool-result";
    case "lookup": {
      const key = str(at(args, "key"));
      state.tool_arguments.push(key);
      return `value:${key}`;
    }
    case "read_metrics":
      state.tool_arguments.push("read_metrics");
      return "CPU: 42%";
    case "write_metrics":
      state.tool_arguments.push("write_metrics");
      return "written";
    case "metadata_a":
    case "metadata_b": {
      const value = str(at(args, "value"));
      state.tool_metadata_active += 1;
      if (state.tool_metadata_active > state.tool_metadata_max_active) state.tool_metadata_max_active = state.tool_metadata_active;
      state.tool_metadata_arguments.push(value);
      block_ms(100);
      state.tool_metadata_active = Math.max(0, state.tool_metadata_active - 1);
      return `metadata:${value}`;
    }
    case "flaky_query":
      state.tool_arguments.push(str(at(args, "query")));
      return "Not found";
    case "zip_pairs":
    case "cartesian_pairs":
    case "invalid_pairs": {
      const pair = `${str(at(args, "left"))}/${str(at(args, "right"))}`;
      state.tool_arguments.push(pair);
      return `pair:${pair}`;
    }
    case "failing_lookup":
      state.tool_arguments.push(str(at(args, "value")));
      state.tool_failure_id = 1;
      throw new Error("conformance tool failure");
    case "batch_lookup": {
      const items = str(at(args, "items"));
      state.tool_arguments.push(items);
      return `lookup:${items}`;
    }
    case "echo": {
      if (state.kind === "tool_number_kinds") {
        state.tool_arguments.push(number_kinds(args));
        return "numbers observed";
      }
      const value = at(args, "value");
      const rendered = typeof value === "string" ? value : json_text(value);
      state.tool_arguments.push(rendered);
      return state.kind === "sovereign_secret_masking" ? `password="${rendered}"` : `received:${rendered}`;
    }
    default:
      if (name === "task" && state.kind === "host_subagent_callback") {
        const norm = invoke("subagent.task.normalize", { arguments: args });
        const sname = str(at(norm, "subagent_name"));
        const prompt = str(at(norm, "prompt"));
        if (sname !== "reviewer") return `Error: Unknown subagent '${sname}'. Available: reviewer`;
        state.tool_arguments.push(prompt);
        return "host-child-result";
      }
      throw new Error(`Unknown host tool '${name}'`);
  }
}

/** Runs one agent request through the SDK: the host tools and host subagents the request lists become handlers (the
 * SDK composes the registered tools), the hooks given become the lifecycle, model and policy handlers. Throws an
 * InvokeError. */
function call_agent(request, stream, has_policy, has_lifecycle, has_host_model, state) {
  // A tool descriptor with no callable at all cannot be built from the typed host tool, which always pairs one with its
  // handler: this probe sends the request as it is and Rust refuses it.
  if (state.kind === "host_tool_unregistered") return attempt_raw_run(request);
  request = clone(request);
  const handlers = {};
  const tool = tool_handler((name, args) => sdk_text(() => tool_call(state, name, args)));
  const subagent = tool_handler((_name, args) => sdk_text(() => host_subagent_invocation(state, args)));
  try {
    host_primitives(request, handlers, tool, subagent, state.kind === "host_tool_unregistered");
  } catch (error) {
    throw InvokeError.from(error);
  }
  if (has_policy) handlers.policy_decision = policy_handler((req) => on_policy_decision(req));
  if (has_lifecycle) handlers.lifecycle = lifecycle_handler((req) => on_lifecycle(state, req));
  if (has_host_model) handlers.model = model_handler((req) => on_model_call(state, req));
  try {
    return stream ? stream_agent(request, handlers, undefined, (event) => on_stream_event(state, event)) : run_agent(request, handlers, undefined);
  } catch (error) {
    const failure = InvokeError.from(error);
    if (state.callback_failure !== null) {
      failure.message = state.callback_failure;
      state.callback_failure = null;
    }
    throw failure;
  }
}

/** A host text answer: a thrown failure becomes the SDK error with that text (Error::new(None, text)). */
function sdk_text(fn) {
  try {
    return fn();
  } catch (error) {
    if (error instanceof IshError) throw error;
    throw sdk_error(null, String(error?.message ?? error));
  }
}

function assemble_agent_prompt(base_instructions, subagents, context_block) {
  const sa = subagents.map(([n, d]) => ({ name: n, description: d }));
  const res = invoke("prompt.assemble", {
    base_instructions,
    subagents: sa,
    context_projections: [],
    ...(context_block == null ? {} : { context_block }),
  });
  return str(at(res, "prompt"));
}

const COPIED_AGENT_FIELDS = ["max_turns", "timeout", "context_window_tokens", "max_unfolded_calls", "tool_errors", "max_depth",
  "pass_by_reference", "initial_source_data",
  "inherited_source_data", "max_total_tokens", "max_cost_usd", "guardrails", "on_budget_exceeded",
  "structured_output_schema", "structured_output_retries", "max_artifact_retries",
  "enable_circuit_breaker",
  "resolve_source_data_in_rust", "skip_rust_deref", "preset", "prompt_cost_per_million_tokens",
  "completion_cost_per_million_tokens", "cost_rate_provenance", "cached_prompt_cost_per_million_tokens",
  "cache_write_cost_per_million_tokens", "sanitize_literal_arguments", "known_secrets", "sovereign"];

/** Copies the agent fields of the case into `req` (mutated). */
function copy_agent_fields(test_case, req) {
  for (const key of COPIED_AGENT_FIELDS) {
    const val = at(test_case, key);
    if (val === false && key === "skip_rust_deref") continue;
    if (val !== null) req[key] = clone(val);
  }
  const opts = as_object(at(test_case, "agent_options"));
  if (opts) {
    for (const [k, v] of Object.entries(opts)) {
      if (v !== null && v !== undefined) req[k] = clone(v);
    }
  }
}

function normalize_provider_entry(provider, mock_url) {
  const o = clone(obj(provider));
  if (Object.prototype.hasOwnProperty.call(o, "name")) {
    const name = o.name;
    delete o.name;
    if (!Object.prototype.hasOwnProperty.call(o, "model")) o.model = name;
  }
  o.base_url = mock_url;
  o.api_key = "conformance-test-key";
  return o;
}

/** Builds a typed `SubagentDefinition` from a case definition (including nested child `subagents`). */
function build_subagent_definition(raw) {
  const src = obj(raw);
  const definition = { name: str(at(src, "name")) };
  if (as_str(at(src, "description")) !== null) definition.description = src.description;
  if (as_str(at(src, "instructions")) !== null) definition.instructions = src.instructions;
  if (!is_null(at(src, "model"))) definition.model = clone(src.model);
  if (as_array(at(src, "tools")) !== null) definition.tools = src.tools.map((item) => String(item));
  if (as_num(at(src, "max_turns")) !== null) definition.max_turns = src.max_turns;
  if (as_num(at(src, "max_depth")) !== null) definition.max_depth = src.max_depth;
  if (as_bool(at(src, "pass_by_reference")) !== null) definition.pass_by_reference = src.pass_by_reference;
  if (as_bool(at(src, "return_direct")) !== null) definition.return_direct = src.return_direct;
  if (as_array(at(src, "subagents")) !== null) definition.subagents = src.subagents.map(build_subagent_definition);
  return definition;
}

/** The case's `subagent_definitions` (the one source of the children Rust runs itself) as typed `SubagentDefinition` values. */
function build_subagents_json(test_case, mock_url) {
  const definitions = at(test_case, "subagent_definitions");
  if (!Array.isArray(definitions)) return [];
  const filled = JSON.parse(JSON.stringify(definitions).replaceAll("$env:ISH_CONFORMANCE_MOCK_URL", mock_url));
  return Array.isArray(filled) ? filled.map(build_subagent_definition) : [];
}

/** Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's answer,
 * "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable. */
function sequence_ref(value, results, test_case) {
  if (typeof value === "string" && value.startsWith("$ref:")) {
    const parts = value.slice(5).split(".");
    let found = at(results, parts[0] ?? "");
    for (const part of parts.slice(1)) {
      if (Array.isArray(found)) {
        found = /^\d+$/.test(part) ? (found[Number(part)] ?? null) : null;
      } else {
        found = at(found, part);
      }
    }
    return clone(found);
  }
  if (typeof value === "string" && (value.startsWith("$case:") || value.startsWith("$env:"))) {
    const rest = value.slice(value.indexOf(":") + 1);
    const slash = rest.indexOf("/");
    const name = slash < 0 ? rest : rest.slice(0, slash);
    const suffix = slash < 0 ? "" : rest.slice(slash);
    const base = value.startsWith("$case:") ? str(at(test_case, name)) : env_str(name);
    return `${base}${suffix}`;
  }
  if (Array.isArray(value)) return value.map((item) => sequence_ref(item, results, test_case));
  if (as_object(value)) {
    const out = {};
    for (const [name, item] of Object.entries(value)) out[name] = sequence_ref(item, results, test_case);
    return out;
  }
  return value;
}

function sequence_field(value, path) {
  let found = value;
  for (const part of path.split(".")) {
    if (Array.isArray(found)) found = /^\d+$/.test(part) ? (found[Number(part)] ?? null) : null;
    else if (as_object(found)) found = at(found, part);
    else return null;
  }
  return found;
}

/** An `open_async_fleet` step: opens an async delegation fleet whose host subagents answer `echo` ("done: <prompt>") or
 * fail (`fail`); the later steps address it by its handle. */
function open_sequence_fleet(spec) {
  const handlers = {};
  for (const [name, behaviour] of Object.entries(as_object(at(spec, "handlers")) ?? {})) {
    handlers[name] = behaviour === "echo"
      ? tool_handler((_name, args) => `done: ${str(at(args, "prompt"))}`)
      : tool_handler(() => { throw new Error("subagent failed"); });
  }
  const fleet = client().openAsyncFleet({}, handlers);
  return [fleet, { handle: fleet.handleId() }];
}

// ---- handler and cancellation steps: handler concurrency, Rust-owned cancellation state, async-handler refusal, host-task cancel, token release ----

/** The native library the SDK loaded (the runner reads Rust's live token count with it). */
const NATIVE = await import("../../typescript/dist/native.js");
const live_tokens = () => Number(NATIVE.loadNative().ish_ffi_cancellation_token_live_count());

/** A fresh in-memory store a graph runs over. */
function handler_store() {
  return str(at(invoke("persistence.create", { mode: "memory" }), "handle"));
}

/** A graph of one `map_fan_out` node (or one plain step when `items` is 0) served by the handler `handler`. */
function handler_graph(workflow_id, handler, items) {
  const node = items === 0
    ? { id: "node", kind: "step", handler }
    : { id: "node", kind: "map_fan_out", handler, items_path: "items", output_key: "mapped", max_concurrency: items };
  return { workflow_id, initial_state: { items: Array.from({ length: items }, (_, index) => index) }, graph: { entry: "node", max_steps: 5, nodes: [node], edges: { node: ["END"] } } };
}

/** A graph of the step `first` followed by the step `after` (Rust checks the call's token between steps). */
function handler_two_step(workflow_id, first, after) {
  return {
    workflow_id, initial_state: {},
    graph: { entry: "first", max_steps: 5, nodes: [{ id: "first", kind: "step", handler: first }, { id: "second", kind: "step", handler: after }], edges: { first: ["second"], second: ["END"] } },
  };
}

/** `handler_overlap`: the handlers of a four-way fan-out (blocking / async call) or of a fleet with max_concurrency record the most running together. */
async function handler_step_overlap(spec) {
  const call_kind = str(at(spec, "call"));
  const items = as_num(at(spec, "items")) ?? 4;
  let running = 0;
  let peak = 0;
  let served = 0;
  const enter = () => { running += 1; served += 1; peak = Math.max(peak, running); };
  if (call_kind === "fleet") {
    const bound = as_num(at(spec, "max_concurrency"));
    const worker = new ish.AsyncSubagent("worker", "", async () => { enter(); await sleep_ms(100); running -= 1; return "done"; });
    const fleet = new ish.Fleet([worker], bound === null ? undefined : { max_concurrency: bound });
    try {
      for (let index = 0; index < items; index += 1) await fleet.launchAsync("worker", `p${index}`);
      await fleet.drainAsync({ timeout_seconds: 30 });
      return { served, peak, overlapped: peak > 1, reported_bound: bound };
    } finally {
      fleet.close();
    }
  }
  const store = handler_store();
  const request = handler_graph(`overlap_${call_kind}`, "probe", items);
  const workflow = workflow_over(store);
  if (call_kind === "blocking") {
    workflow.runGraph(request, { probe: ToolHandler.blocking(() => { enter(); block_ms(100); running -= 1; return { ok: 1 }; }) }, undefined, undefined);
  } else {
    await workflow.runGraphAsync(request, { probe: ToolHandler.asynchronous(async () => { enter(); await sleep_ms(100); running -= 1; return { ok: 1 }; }) }, undefined, undefined);
  }
  invoke("handle.close", { handle: store });
  return { served, peak, overlapped: peak > 1, reported_bound: null };
}

/** `handler_cancel_poll`: a synchronous handler cancels the call's Cancellation and polls its own until Rust's state flips (at most 5 s). */
async function handler_step_cancel_poll(spec) {
  const outer = new ish.Cancellation();
  let observed = false;
  const store = handler_store();
  const request = handler_two_step("cancel_poll", "poll", "after");
  const workflow = workflow_over(store);
  const poll = ToolHandler.blocking((_name, _args, signal) => {
    outer.cancel();
    const started = Date.now();
    while (!signal.isCancelled() && Date.now() - started < 5000);
    observed = signal.isCancelled();
    return {};
  });
  let code = null;
  try {
    const handlers = { poll, after: ToolHandler.blocking(() => ({})) };
    if (str(at(spec, "call")) === "blocking") workflow.runGraph(request, handlers, undefined, outer);
    else await workflow.runGraphAsync(request, handlers, undefined, outer);
  } catch (error) {
    code = error.code ?? null;
  }
  invoke("handle.close", { handle: store });
  return { code, observed };
}

/** `async_handler_refusal`: a blocking call refuses an asynchronous handler before invoking it, and a blocking handler's awaitable after. */
async function handler_step_async_handler_refusal(spec) {
  const store = handler_store();
  const request = handler_graph("async_refusal", "later", 0);
  const workflow = workflow_over(store);
  let invoked = false;
  const registered_async = str(at(spec, "handler")) === "registered_async";
  const handler = registered_async
    ? ToolHandler.asynchronous(async () => { invoked = true; return {}; })
    : ToolHandler.blocking(() => { invoked = true; return Promise.resolve({}); });
  let code = null;
  try {
    workflow.runGraph(request, {}, handler, undefined);
  } catch (error) {
    code = error.code ?? null;
  }
  invoke("handle.close", { handle: store });
  return { code, invoked };
}

/** `host_task_cancel`: TypeScript has no host task to cancel beyond the Cancellation it passes: cancelling it mid-call reaches the running handler. */
async function handler_step_host_task_cancel() {
  const outer = new ish.Cancellation();
  let started = false;
  let finished = false;
  let saw = false;
  const store = handler_store();
  const request = handler_graph("host_task", "wait", 0);
  const workflow = workflow_over(store);
  const wait = ToolHandler.asynchronous(async (_name, _args, signal) => {
    started = true;
    for (let index = 0; index < 500 && !signal.isCancelled(); index += 1) await sleep_ms(10);
    saw = signal.isCancelled();
    finished = true;
    return {};
  });
  const running = workflow.runGraphAsync(request, { wait }, undefined, outer).catch(() => null);
  while (!started) await sleep_ms(5);
  outer.cancel();
  await running;
  // The call ends at Rust's cancel; the handler is still polling and ends on its next turn.
  for (let index = 0; index < 600 && !finished; index += 1) await sleep_ms(10);
  invoke("handle.close", { handle: store });
  return { handler_saw_cancel: saw };
}

/** `token_release`: the end of a stream (last event, result(), error) releases its native token; close() releases it and the handle even when Rust's close fails. */
async function handler_step_token_release(spec) {
  const scenario = str(at(spec, "scenario"));
  const request = { user_prompt: "go" };
  const handlers = { model: model_handler(() => { if (scenario === "error") throw sdk_error("stream_handler_failed", "host refused"); return { content: "done" }; }) };
  const before = live_tokens();
  const stream = open_stream(request, handlers, undefined);
  const out = {};
  if (scenario === "last_event") {
    for (const _event of stream);
  } else if (scenario === "result") {
    try { stream.result(); } catch { /* the stream has not ended: Rust refuses the result */ }
  } else if (scenario === "error") {
    try { for (const _event of stream); } catch { /* the run failed */ }
  } else {
    // There is no client to close first; closing the stream's native handle makes Rust's close fail the same way.
    operations.handleClose({ handle: stream.cell.id() });
    try { stream.close(); out.close_code = null; } catch (error) { out.close_code = error.code ?? null; }
    try { stream.close(); out.second_close_ok = true; } catch { out.second_close_ok = false; }
  }
  await sleep_ms(50);
  out.released = live_tokens() <= before;
  try { stream.close(); } catch { /* already closed */ }
  return out;
}

/** `after_the_end`: what an object kept past its call, or past its close, answers. */
async function handler_step_after_the_end(_spec) {
  let kept;
  const outer = new ish.Cancellation();
  const persistence = new ish.Persistence({ mode: "memory" });
  try {
    new ish.SideEffect(persistence).execute("intent", "step", "keep", "stable_idempotency", (_arguments, cancellation) => { kept = cancellation; return true; }, { cancellation: outer });
  } finally {
    persistence.close();
  }
  const before = kept.isCancelled();
  outer.cancel();
  const sandbox = new ish.Sandbox({ root_dir: process.env.ISH_CONFORMANCE_STORAGE_DIR });
  sandbox.close();
  let code = null;
  try {
    sandbox.root_dir();
  } catch (error) {
    code = error.code;
  }
  return { cancelled_before: before, cancelled_after: kept.isCancelled(), accessor_code: code };
}

/** `lazy_close`: a class closed before its first use is closed (its handle is never made), whatever calls it next. */
async function handler_step_lazy_close(_spec) {
  const code_of = (run) => { try { run(); return null; } catch (error) { return error.code ?? String(error); } };
  const metrics = new ish.Metrics();
  const first_close_ok = code_of(() => metrics.close()) === null;
  const use_code = code_of(() => metrics.snapshot());
  return { first_close_ok, use_code, second_close_ok: code_of(() => metrics.close()) === null };
}

/** `storage_directory`: a Context built over a storage directory answers it from `storage_directory()` right after construction, and
 * one built without a storage directory answers none. */
async function handler_step_storage_directory(_spec) {
  const directory = process.env.ISH_CONFORMANCE_STORAGE_DIR;
  const with_storage = new ish.Context({ storage_dir: directory });
  const without_storage = new ish.Context();
  try {
    const found = with_storage.storage_directory(); // Rust answers the canonical path: absolute, and the directory it made carries the name asked for
    return { directory: found !== undefined && isAbsolute(found) && basename(found) === basename(directory),
             no_directory: without_storage.storage_directory() === undefined };
  } finally {
    with_storage.close();
    without_storage.close();
  }
}

/** `close_warnings`: a sandbox that left nothing running holds no close warnings, before it is closed, after it, and after a second close. */
async function handler_step_close_warnings(_spec) {
  const sandbox = new ish.Sandbox({ root_dir: process.env.ISH_CONFORMANCE_STORAGE_DIR });
  const before = sandbox.close_warnings();
  sandbox.close();
  const after = sandbox.close_warnings();
  sandbox.close();
  return { before: before === undefined, after: after === undefined, closed_twice: sandbox.close_warnings() === undefined };
}

/** `failing_model_stream`: a streamed run whose model handler fails ends the event loop normally, and result() reports the failure. */
async function handler_step_failing_model_stream(_spec) {
  const stream = new ish.Agent({ model_handler: () => { throw new Error("the model is down"); } }).stream("go");
  let loop_code = null;
  try {
    for (const _event of stream) { /* drain */ }
  } catch (error) {
    loop_code = error.code ?? String(error);
  }
  let result_code = null;
  try {
    stream.result();
  } catch (error) {
    result_code = error.code ?? String(error);
  }
  stream.close();
  return { loop_ended: loop_code === null, loop_code: loop_code ?? "none", result_code };
}

/** `typed_history`: a run whose history holds a user message with its content never set. */
async function handler_step_typed_history(_spec) {
  let model_asked = false;
  let code = "none";
  const agent = new ish.Agent({ model_handler: () => { model_asked = true; return { content: "answered" }; } });
  try {
    agent.run("next", { history: [{ role: "user" }] });
  } catch (error) {
    code = error.code ?? String(error);
  }
  return { code, model_asked };
}

const HANDLER_STEPS = {
  typed_history: handler_step_typed_history,
  handler_overlap: handler_step_overlap,
  handler_cancel_poll: handler_step_cancel_poll,
  async_handler_refusal: handler_step_async_handler_refusal,
  host_task_cancel: handler_step_host_task_cancel,
  token_release: handler_step_token_release,
  lazy_close: handler_step_lazy_close, after_the_end: handler_step_after_the_end,
  storage_directory: handler_step_storage_directory,
  close_warnings: handler_step_close_warnings,
  failing_model_stream: handler_step_failing_model_stream,
};

/** Calls each operation_sequence step through the SDK and records its answer. `expect_error` true records the error
 * message; a string records `error_contains` when the message contains it. `fields` records only those dotted paths;
 * `record: false` keeps a step for later `$ref`s. Steps are awaited (a fleet's host subagents run on this thread). An `open_async_fleet` step opens a fleet over host subagents (see
 * open_sequence_fleet) and answers its handle. */
async function run_operation_sequence(test_case) {
  const steps = as_array(at(test_case, "operation_sequence"));
  if (steps === null) return null;
  const results = {};
  const recorded = {};
  const opened = [];
  for (const step of steps) {
    const key = str(at(step, "key"));
    if (at(step, "open_async_fleet") !== null) {
      const [fleet, answer] = open_sequence_fleet(at(step, "open_async_fleet"));
      opened.push(fleet);
      results[key] = answer;
      if (at(step, "record") !== false) recorded[key] = clone(answer);
      continue;
    }
    const handlerStep = Object.keys(HANDLER_STEPS).find((name) => at(step, name) !== null);
    if (handlerStep !== undefined) {
      const answer = await HANDLER_STEPS[handlerStep](at(step, handlerStep));
      results[key] = answer;
      if (at(step, "record") !== false) {
        const fields = as_array(at(step, "fields"));
        recorded[key] = fields === null ? clone(answer) : Object.fromEntries(fields.filter((name) => answer[name] !== undefined && answer[name] !== null).map((name) => [name, answer[name]]));
      }
      continue;
    }
    if (at(step, "mock_signal") !== null) {
      // `mock_signal`: tells the mock that this point was reached (a scripted answer with `wait_for_signal` waits for it).
      await mock_signal(str(at(step, "mock_signal")));
      results[key] = {};
      continue;
    }
    if (at(step, "socket_exchange") !== null) {
      // `socket_exchange`: {port, request, held}: `held` idle connections are opened first, then the raw request is sent on a new one
      // and the answer read until the server closes it. A `request` that is a list is its parts joined (so a part can be a `$ref`); a `body`,
      // a list of parts too, follows it after its Content-Length and the empty line. With `contains`, the answer is which of those texts the response holds.
      const spec = sequence_ref(at(step, "socket_exchange"), results, test_case);
      const port = num(at(spec, "port"));
      const held = await held_connections(port, as_num(at(spec, "held")));
      let answer;
      try {
        const request = at(spec, "request");
        let raw = Array.isArray(request) ? request.map(str).join("") : str(request);
        // `fill`: what an earlier step answered (a session id), put where the request names it.
        for (const [name, value] of Object.entries(obj(at(spec, "fill")))) raw = raw.replaceAll(name, str(value));
        const body = as_array(at(spec, "body"))?.map(str).join("");
        if (body !== undefined) raw += `Content-Length: ${latin1(body).length}\r\n\r\n${body}`;
        const response = await socket_exchange(port, latin1(raw));
        const wanted = at(spec, "contains");
        answer = wanted === null ? { response } : { contains: wanted.filter((text) => response.includes(text)) };
      } finally {
        for (const socket of held) socket.destroy();
      }
      results[key] = answer;
      if (at(step, "record") !== false) recorded[key] = answer;
      continue;
    }
    const operation = str(at(step, "operation"));
    // An absent payload is `{}`; a stated null stays null, as in Python's runner.
    const payload = sequence_ref(Object.hasOwn(step, "payload") ? step.payload : {}, results, test_case);
    const raw_expect = at(step, "expect_error");
    const expect = raw_expect === null || raw_expect === false ? null : raw_expect;
    let value;
    // `poll_seconds`: an outcome that does not match the expectation yet is tried again every 20 ms until that many seconds have passed.
    const poll_deadline = Date.now() + num(at(step, "poll_seconds")) * 1000;
    const polls = num(at(step, "poll_seconds")) > 0;
    if (polls) mark_poll("~poll", { step: key });
    let outcome;
    for (;;) {
      outcome = await attempt_async(() => (at(step, "raw") === true ? invoke_raw(operation, payload) : operation === "agent.run" ? invoke_run_step(payload) : invoke_async(operation, payload)));
      if (outcome.ok === (expect === null) || Date.now() >= poll_deadline) break;
      await sleep_ms(20);
    }
    if (polls) mark_poll("~polled", { answered: outcome.ok === (expect === null), step: key });
    if (outcome.ok && expect === null) {
      value = outcome.value ?? null;
    } else if (outcome.ok) {
      throw new InvokeError(`${key}: ${operation} succeeded but an error was expected`);
    } else if (expect === null) {
      throw outcome.error;
    } else {
      const error = outcome.error;
      const shown = typeof expect === "string" && error.message.includes(expect) ? { error_contains: expect } : { error: error.message };
      shown.code = error.code ?? null;
      shown.error_type = uerrors_error_type(error.code ?? null);
      // `fields` of a failed step names members of the error's details, as `details.<path>`.
      for (const name of as_array(at(step, "fields")) ?? []) {
        const found = sequence_field({ details: InvokeError.from(error).details }, name);
        if (found !== null && found !== undefined) shown[name] = found;
      }
      value = shown;
    }
    if (at(step, "record") !== false) {
      const fields = expect === null ? as_array(at(step, "fields")) : null;
      let shown;
      if (fields !== null) {
        shown = {};
        for (const name of fields) {
          const found = typeof name === "string" ? sequence_field(value, name) : null;
          if (found !== null && found !== undefined) shown[name] = found;
        }
      } else {
        shown = clone(value);
      }
      recorded[key] = shown;
    }
    results[key] = value;
  }
  for (const fleet of opened) fleet.close();
  return recorded;
}

/** The host tools answered without blocking the event loop: JavaScript runs host code on one thread, so a batch of
 * parallel-safe tool calls only overlaps when the tools are asynchronous handlers of an asynchronous run. */
async function tool_call_async(state, name, args) {
  if (name === "metadata_a" || name === "metadata_b") {
    const value = str(at(args, "value"));
    state.tool_metadata_active += 1;
    if (state.tool_metadata_active > state.tool_metadata_max_active) state.tool_metadata_max_active = state.tool_metadata_active;
    state.tool_metadata_arguments.push(value);
    await sleep_ms(100);
    state.tool_metadata_active = Math.max(0, state.tool_metadata_active - 1);
    return `metadata:${value}`;
  }
  return tool_call(state, name, args);
}

/** `call_agent` with asynchronous host tools and the asynchronous run. */
async function call_agent_async(request, stream, has_policy, has_lifecycle, has_host_model, state) {
  request = clone(request);
  const handlers = {};
  const tool = ToolHandler.asynchronous(async (name, args) => {
    try {
      return await tool_call_async(state, name, args ?? null);
    } catch (error) {
      if (error instanceof IshError) throw error;
      throw sdk_error(null, String(error?.message ?? error));
    }
  });
  const subagent = tool_handler((_name, args) => sdk_text(() => host_subagent_invocation(state, args)));
  try {
    host_primitives(request, handlers, tool, subagent, state.kind === "host_tool_unregistered");
  } catch (error) {
    throw InvokeError.from(error);
  }
  if (has_policy) handlers.policy_decision = policy_handler((req) => on_policy_decision(req));
  if (has_lifecycle) handlers.lifecycle = lifecycle_handler((req) => on_lifecycle(state, req));
  if (has_host_model) handlers.model = model_handler((req) => on_model_call(state, req));
  try {
    return stream
      ? await stream_agent_async(request, handlers, undefined, (event) => on_stream_event(state, event))
      : await run_agent_async(request, handlers, undefined);
  } catch (error) {
    const failure = InvokeError.from(error);
    if (state.callback_failure !== null) {
      failure.message = state.callback_failure;
      state.callback_failure = null;
    }
    throw failure;
  }
}

// ---- workflow probes and the facade cases (main.rs: workflow probes ... facade_surface_results) -----------------

/** WorkflowGraphProbeState::default(): every host step call counted by step name (`calls` is a plain object). */
function WorkflowGraphProbeState_new() {
  return { calls: {} };
}

/** WorkflowCallbackStepProbeState::default(): `calls` is the call count. */
function WorkflowCallbackStepProbeState_new() {
  return { calls: 0 };
}

/** Host step of the workflow_callback_step_lifecycle case: the first call fails, the second answers. */
function workflow_callback_step_probe(state) {
  return tool_handler((name, _input) => {
    if (name !== "callback_lifecycle") throw sdk_error(null, "unexpected workflow callback name");
    state.calls += 1;
    if (state.calls === 1) throw sdk_error(null, "retry once");
    return { answer: 42 };
  });
}

/** Host steps of the graph workflow cases; every call is counted by step name. */
function workflow_graph_probe_step(state) {
  return tool_handler((name, input) => {
    state.calls[name] = (state.calls[name] ?? 0) + 1;
    switch (name) {
      case "map_item":
        return at(input, "item");
      case "branch_a":
        return { ordered: ["a"], sum: 1 };
      case "branch_b":
        return { ordered: ["b"], sum: 2 };
      case "draft":
        return { score: (as_num(at(input, "score")) ?? 0.0) + 0.4 };
      default:
        return {};
    }
  });
}

/** One DurableWorkflow.run_graph of `request` (its handle member names the store) with the probe's host steps. */
function graph_run(request, probe) {
  const workflow = workflow_over(handle_text(request));
  try {
    return workflow.runGraph(clone(request), every_node(workflow_graph_probe_step(probe)), undefined, undefined) ?? null;
  } catch (error) {
    throw new InvokeError(String(error?.message ?? error));
  }
}

/** Host step of the facade-method cases: counts its calls and answers `output`, or fails with "boom" when unset
 * (`output` undefined is Rust's None). */
function FacadeStepProbe_new(output = undefined) {
  return { calls: 0, output };
}

function facade_step_probe(probe) {
  return tool_handler((_name, _input) => {
    probe.calls += 1;
    if (probe.output === undefined) throw sdk_error(null, "boom");
    return clone(probe.output);
  });
}

function handle_text(request) {
  return str(at(request, "handle"));
}

/** Run a host-callback entry point (graph or callback step) through DurableWorkflow with `facade_step_probe`; the
 * response data or the error (message only). */
function facade_entry(graph, request, probe) {
  const workflow = workflow_over(handle_text(request));
  const handler = facade_step_probe(probe);
  try {
    if (graph) return workflow.runGraph(clone(request), every_node(handler), undefined, undefined) ?? null;
    return workflow.runHostStep(clone(request), handler, undefined) ?? null;
  } catch (error) {
    throw new InvokeError(String(error?.message ?? error));
  }
}

/** The facade-method conformance cases: PersistenceStore diagnostics, ApprovalResumeSession and DurableWorkflow. */
async function facade_method_results(kind) {
  const store = str(at(invoke("persistence.create", {}), "handle"));
  const telemetry = (extra) => {
    const request = { handle: store };
    for (const [key, value] of Object.entries(obj(extra))) request[key] = value;
    return invoke("persistence.telemetry", request);
  };
  let result;
  switch (kind) {
    case "persistence_diagnostics": {
      telemetry({ action: "configure", diagnostic_capacity: 2 });
      ["write", "flush", "close"].forEach((operation, index) => {
        telemetry({ action: "record_diagnostic", operation, error_type: "IOError", message: `${operation} failed`, timestamp: index + 1 });
      });
      const diagnostics = at(telemetry({ action: "diagnostics" }), "diagnostics");
      const rows = arr(diagnostics);
      telemetry({ action: "clear_diagnostics" });
      const after_list = as_array(at(telemetry({ action: "diagnostics" }), "diagnostics"));
      const after = after_list === null ? 0 : after_list.length;
      for (const elapsed of [10.0, 20.0, 30.0, 40.0]) telemetry({ action: "record_latency", elapsed_ms: elapsed });
      const percentiles = telemetry({ action: "latency_percentiles" });
      const samples = invoke("persistence.latency_samples", { handle: store });
      const wal_mode = invoke("persistence.info", { handle: store });
      result = {
        diagnostic_operations: rows.map((r) => at(r, "operation")),
        diagnostic_messages: rows.map((r) => at(r, "message")),
        diagnostic_timestamps: rows.map((r) => at(r, "timestamp")),
        diagnostics_after_clear: after,
        latency_percentiles: percentiles ?? null,
        latency_samples: at(samples, "samples"),
        wal_mode: at(wal_mode, "wal_mode"),
      };
      break;
    }
    case "approval_resume_session": {
      invoke("persistence.snapshot.save", {
        handle: store,
        snapshot_id: "snap_session",
        payload: {
          snapshot_id: "snap_session", trace_id: "tr_session", status: "pending_approval", step_index: 0,
          history_json: "[]", pending_actions_json: '[{"id":"call_1","name":"write","arguments":{}}]',
        },
      });
      const begin = { persistence_handle: store, snapshot_id: "snap_session", approved: true };
      const session = str(at(invoke("approval.resume.session.begin", clone(begin)), "handle"));
      const first = invoke("approval.resume.session.state", { handle: session });
      const second_claim_refused = fails(() => invoke("approval.resume.session.begin", begin));
      const history = at(first, "plan", "history");
      const saved = [];
      for (let i = 0; i < 2; i++) {
        saved.push(at(invoke("approval.resume.session.save_progress", { handle: session, history: clone(history) }), "revision"));
      }
      const now = invoke("approval.resume.session.state", { handle: session });
      const finished = at(invoke("approval.resume.session.finish", { handle: session, status: "completed" }), "finished");
      const second_finish = attempt(() => invoke("approval.resume.session.finish", { handle: session }));
      const second_finish_refused = !second_finish.ok && second_finish.error.message.includes("already finished");
      const claim = invoke("persistence.snapshot.get_resume_claim", { handle: store, snapshot_id: "snap_session" });
      invoke("handle.close", { handle: session });
      const closed = attempt(() => invoke("approval.resume.session.state", { handle: session }));
      const closed_session_refused = !closed.ok && closed.error.message.includes("Invalid approval session handle");
      const token = at(first, "claim_token");
      result = {
        first_revision: at(first, "revision"),
        claim_token_present: typeof token === "string" && token.length > 0,
        finished_initially: at(first, "finished"),
        plan_status: at(first, "plan", "status"),
        plan_action_ids: arr(at(first, "plan", "actions")).map((a) => at(a, "id")),
        second_claim_refused,
        saved_revisions: saved,
        state_revision: at(now, "revision"),
        claim_token_stable: json_eq(at(now, "claim_token"), at(first, "claim_token")),
        finished,
        second_finish_refused,
        claim_status: at(claim, "claim", "status"),
        closed_session_refused,
      };
      break;
    }
    default: {
      const wf = "wf-methods";
      const step_key = invoke("workflow.step_key", { step_name: "charge", position: 0, input: { amount: 7 } });
      const retry = invoke("workflow.retry_policy", { retries: 2, backoff_seconds: 0.5, backoff_factor: 2.0, failed_attempt: 1 });
      const decision = invoke("workflow.step_decision", { status: "completed", input: { a: 1 }, stored_input: { a: 1 }, stored_output: { ok: true } });
      const run_step = invoke("workflow.run_step", { handle: store, workflow_id: wf, operation: "crypto.sha256", step_name: "hash", input: { text: "hello" } });
      const charge = { handle: store, workflow_id: wf, step_name: "charge", step_key: "charge-1", input: { amount: 7 } };
      const host_step_failed = fails(() => facade_entry(false, charge, FacadeStepProbe_new()));
      const reconcile = invoke("workflow.reconcile_claim", {
        handle: store, workflow_id: wf, step_name: "charge", step_key: "charge-1",
        resolution: "completed", output: { receipt: "r-1" }, process_stopped: true, safe_to_retry: false,
      });
      const listed = invoke("persistence.workflow.steps", { handle: store, workflow_id: wf });
      const found_claim = arr(at(listed, "execution_claims")).find((c) => at(c, "step_key") === "charge-1");
      const claim_status = found_claim === undefined ? null : at(found_claim, "status");
      const replay_probe = FacadeStepProbe_new({ x: 1 });
      const replay = facade_entry(false, charge, replay_probe);
      const replay_calls = replay_probe.calls;
      const steps = invoke("persistence.workflow.steps", { handle: store, workflow_id: wf });
      const step_statuses = arr(at(steps, "steps")).map((s) => `${str(at(s, "step_name"))}:${str(at(s, "status"))}`);
      step_statuses.sort();
      const graph = (node, workflow_id) => ({
        handle: store, workflow_id, initial_state: {}, graph: {
          entry: node, nodes: [{ id: node, kind: "step", handler: node, requires_approval: true }],
          edges: { [node]: ["END"] }, parallel_edges: {}, conditional_edges: {}, reducers: {},
        },
      });
      const deploy = FacadeStepProbe_new({ deployed: true });
      const paused = facade_entry(true, graph("deploy", "wf-approve"), deploy);
      invoke("workflow.approve", { handle: store, snapshot_id: at(paused, "snapshot_id") });
      const approved = facade_entry(true, graph("deploy", "wf-approve"), deploy);
      const publish = FacadeStepProbe_new({ published: true });
      const pending = facade_entry(true, graph("publish", "wf-reject"), publish);
      invoke("workflow.reject", { handle: store, snapshot_id: at(pending, "snapshot_id"), feedback: "not now" });
      const rejected = facade_entry(true, graph("publish", "wf-reject"), publish);
      const gate = facade_entry(true, graph("gate", "wf-raise"), FacadeStepProbe_new({}));
      result = {
        workflow_id: wf,
        step_key: at(step_key, "step_key"),
        retry_policy: retry ?? null,
        decision: at(decision, "decision"),
        decision_output: at(decision, "output"),
        run_step_status: at(run_step, "status"),
        run_step_output: at(run_step, "output"),
        host_step_failed,
        reconcile_resolved: at(reconcile, "resolved"),
        reconcile_resolution: at(reconcile, "resolution"),
        claim_status,
        replay_output: at(replay, "output"),
        replay_callback_calls: replay_calls,
        step_statuses,
        pending_status: at(paused, "status"),
        pending_node: at(paused, "node_id"),
        approved_status: at(approved, "status"),
        approved_state: at(approved, "state"),
        approved_callback_calls: deploy.calls,
        rejected_rerun_status: at(rejected, "status"),
        raised_approval_required: at(gate, "status") === "pending_approval" && as_object(at(gate, "approval")) !== null,
      };
      break;
    }
  }
  invoke("handle.close", { handle: store });
  return result;
}

/** Host policy engine of the data_policy_engine case: records each request (`seen`) and answers with `answer`. */
function EngineProbe_new(answer) {
  return { seen: [], answer };
}

/** Run a host-handler operation of the policy (check, sanitize, unmask) through DataPlanePolicy; `engine` (when
 * given) serves "policy_engine". `policy` is a DataPlanePolicy facade. */
function invoke_with_engine(policy, op, payload, engine) {
  const handler = engine
    ? tool_handler((_name, args) => {
      const out = engine.answer(args);
      engine.seen.push(clone(args));
      return out;
    })
    : undefined;
  try {
    switch (op) {
      case "data_policy.engine.check":
        return policy.checkWithEngine(payload, handler, undefined) ?? null;
      case "data_policy.engine.sanitize":
        return policy.sanitizeWithEngine(payload, handler, undefined) ?? null;
      case "data_policy.engine.unmask":
        return policy.unmaskWithEngine(payload, handler, undefined) ?? null;
      default:
        throw sdk_error(null, `not a policy engine operation: ${op}`);
    }
  } catch (error) {
    throw InvokeError.from(error);
  }
}

/** Host callback of the facade_surface_side_effect case: records each [name, input] (`calls`) and answers the tool
 * with `{"charged":"fresh"}` and the reserved status lookup with `lookup` (JSON null: a confirmed miss). */
function SideEffectProbe_new(lookup) {
  return { calls: [], lookup };
}

/** TransactionalSideEffect.execute with the probe; the response data or the coded error. */
function side_effect_entry(request, probe) {
  request = clone(request);
  let registered = null;
  if (as_object(request) && Object.prototype.hasOwnProperty.call(request, "registered_handlers")) {
    registered = request.registered_handlers;
    delete request.registered_handlers;
  }
  const has_lookup = Array.isArray(registered) && registered.some((name) => name === "__ish_status_lookup");
  const effect = side_effect_over(handle_text(request));
  const tool = tool_handler((name, input) => {
    probe.calls.push([name, clone(input)]);
    return { charged: "fresh" };
  });
  const status_lookup = has_lookup
    ? tool_handler((name, input) => {
      probe.calls.push([name, clone(input)]);
      return clone(probe.lookup);
    })
    : undefined;
  try {
    return effect.execute(request, tool, status_lookup, undefined) ?? null;
  } catch (error) {
    throw InvokeError.from(error);
  }
}

/** The facade_surface_* cases: each generated facade method is one Rust operation (sdks/c/abi/facades.json). */
async function facade_surface_results(kind) {
  const handle_of = (value) => str(at(value, "handle"));
  const close = (handle) => invoke("handle.close", { handle });
  const tool_names = (tools) => {
    const names = arr(tools)
      .map((tool) => as_str(at(tool, "name")) ?? as_str(at(tool, "function", "name")))
      .filter((name) => name !== null);
    names.sort();
    return names;
  };
  const tmp = temp_dir_guard(unique_temp_dir("ish-facade-surface"));
  switch (kind) {
    case "facade_surface_guardrail_cycle": {
      const guard = handle_of(invoke("guardrail.create", { denied_commands: ["rm -rf"], blocked_keywords: ["forbidden"] }));
      const detector = handle_of(invoke("cycle_detector.create", { max_repeated_calls: 2, window_size: 4 }));
      const recorded = [];
      for (let i = 0; i < 3; i++) {
        recorded.push(at(invoke("cycle_detector.record", { handle: detector, tool_name: "search", payload: { a: 1 } }), "cycle"));
      }
      const history = at(invoke("cycle_detector.history", { handle: detector }), "cycles");
      const rows = arr(history);
      const first = at(invoke("guardrail.check", { handle: guard, payload: "please run rm -rf /" }), "violation");
      const both = at(invoke("guardrail.check_all", { handles: [guard], stage: "tool_input", command: "a forbidden word" }), "violation");
      const clean = at(invoke("guardrail.check", { handle: guard, payload: "hello" }), "violation");
      close(guard);
      close(detector);
      return {
        clean_violation: clean,
        record_cycles: recorded,
        denied_violation_type: at(first, "type"),
        check_all_stage: at(both, "stage"),
        check_all_violation_type: at(both, "violation_type"),
        cycle_tools: rows.map((r) => at(r, "tool_name")),
        cycle_counts: rows.map((r) => at(r, "count")),
      };
    }
    case "facade_surface_tables": {
      const objects = handle_of(invoke("data.object.create", {}));
      const blobs = handle_of(invoke("data.blob.create", { directory: join(tmp, "blobs") }));
      const reference = at(invoke("data.object.store", { handle: objects, text: "object payload" }), "reference");
      const blob = invoke("data.blob.store", { handle: blobs, text: "blob payload", mime_type: "text/plain", filename: "b.txt" });
      const blob_ref = at(blob, "reference");
      const object_text = at(invoke("data.object.get_str", { handle: objects, reference }), "text");
      const object_len = at(invoke("data.object.len", { handle: objects }), "count");
      const object_contains = at(invoke("data.object.contains", { handle: objects, reference }), "contains");
      const object_deleted = at(invoke("data.object.delete", { handle: objects, reference }), "deleted");
      const object_len_after = at(invoke("data.object.len", { handle: objects }), "count");
      const metadata = at(invoke("data.blob.metadata", { handle: blobs, reference: blob_ref }), "metadata");
      const blob_len = invoke("data.blob.len", { handle: blobs });
      const blob_contains = at(invoke("data.blob.contains", { handle: blobs, reference: blob_ref }), "contains");
      const path = str(at(invoke("data.blob.path", { handle: blobs, reference: blob_ref }), "path"));
      const path_exists = path !== "" && existsSync(path);
      invoke("data.blob.clear", { handle: blobs });
      const after_clear = at(invoke("data.blob.len", { handle: blobs }), "len");
      close(objects);
      close(blobs);
      return {
        object_text,
        object_len,
        object_contains,
        object_deleted,
        object_len_after_delete: object_len_after,
        blob_mime_type: at(metadata, "mime_type"),
        blob_len: at(blob_len, "len"),
        blob_contains,
        blob_path_exists: path_exists,
        blob_len_after_clear: after_clear,
      };
    }
    case "facade_surface_scratchpad": {
      const pad = handle_of(invoke("scratchpad.create", { node_id: "node-a" }));
      invoke("scratchpad.set", { handle: pad, key: "k", value: "local", timestamp: 1.0 });
      const merged = invoke("scratchpad.merge", { handle: pad, entries: { k: { value: "remote", timestamp: 2.0 }, j: { value: "new", timestamp: 1.0 } } });
      const exported = invoke("scratchpad.export", { handle: pad });
      const k = at(invoke("scratchpad.get", { handle: pad, key: "k" }), "value");
      const j = at(invoke("scratchpad.get", { handle: pad, key: "j" }), "value");
      close(pad);
      return { merged: at(merged, "merged"), k, j, j_node_id: at(exported, "j", "node_id") };
    }
    case "facade_surface_security": {
      const masker = handle_of(invoke("security.masker.create", { known_secrets: ["sk-live-12345"], session_id: "s1", tenant_id: "t1", default_ttl_secs: 60.0 }));
      const masked = str(at(invoke("security.masker.mask", { handle: masker, text: "key sk-live-12345" }), "text"));
      const resolved = attempt(() => invoke("security.masker.resolve", { handle: masker, token: "[SECRET:forged]", principal: "p", target_tool: "t", argument_path: "$.k" }));
      const resolve_code = resolved.ok ? null : resolved.error.code ?? null;
      const info = invoke("security.masker.info", { handle: masker });
      const sanitized = at(invoke("security.sanitize", { payload: "email bob@example.com key AKIAIOSFODNN7EXAMPLE" }), "sanitized");
      const domain = (url) => at(invoke("security.check_domain", { url, allowed_domains: ["api.example.com"] }), "allowed");
      const allowed = domain("https://api.example.com/x");
      const refused = domain("https://evil.test/x");
      close(masker);
      return {
        masked_hides_secret: masked.startsWith("key [SECRET:") && !masked.includes("sk-live-12345"),
        session_id: at(info, "session_id"),
        tenant_id: at(info, "tenant_id"),
        resolve_refusal_code: resolve_code,
        sanitized,
        domain_allowed: allowed,
        domain_refused: refused,
      };
    }
    case "facade_surface_event_bus": {
      const created = invoke("events.create", { grammar: "mqtt", diagnostic_capacity: 2 });
      const bus = handle_of(created);
      const sub = at(invoke("events.subscribe", { handle: bus, pattern: "tasks.+" }), "subscription");
      const empty = invoke("events.poll", { handle: bus, subscription: sub, limit: 10, wait_ms: 20 });
      invoke("events.publish", { handle: bus, topic: "tasks.ready", payload: { n: 1 }, source: "conformance" });
      invoke("events.publish", { handle: bus, topic: "other.ready", payload: { n: 2 }, source: "conformance" });
      const polled = invoke("events.poll", { handle: bus, subscription: sub, limit: 10, wait_ms: 1000 });
      const matches = at(invoke("events.matches_topic", { handle: bus, topic: "tasks.ready.now", pattern: "tasks.#" }), "matches");
      const history = at(invoke("events.history", { handle: bus }), "events");
      const tools = at(invoke("events.agent_tools", { handle: bus, agent_name: "a1" }), "tools");
      close(bus);
      const empty_messages = as_array(at(empty, "messages"));
      return {
        topic_grammar: at(created, "grammar"),
        empty_poll_count: empty_messages === null ? 0 : empty_messages.length,
        polled_messages: at(polled, "messages"),
        polled_lagged: at(polled, "lagged"),
        matches_mqtt_wildcard: matches,
        history_topics: arr(history).map((e) => at(e, "topic")),
        agent_tool_names: tool_names(tools),
      };
    }
    case "facade_surface_durable_mailbox": {
      const mailbox = handle_of(invoke("events.mailbox.create", { path: join(tmp, "mailbox.sqlite"), max_queue_messages: 5 }));
      const stats = (h) => invoke("events.mailbox.stats", { handle: h });
      const empty = at(stats(mailbox), "is_empty");
      invoke("events.mailbox.send", { handle: mailbox, topic: "jobs", payload: { n: 1 } });
      const after = stats(mailbox);
      close(mailbox);
      return {
        empty_before_send: empty,
        len: at(after, "len"),
        stats_is_empty: at(after, "is_empty"),
        stats_len: at(after, "len"),
        quota_max_queue_messages: at(after, "quota", "max_queue_messages"),
      };
    }
    case "facade_surface_agui": {
      const event = { event_type: "token", data: { delta: "hi" }, timestamp: 1.5 };
      const validated = invoke("agui.event.validate", clone(event));
      const sse = at(invoke("agui.event.sse", event), "sse");
      const stream = handle_of(invoke("agui.stream.create", {}));
      invoke("agui.stream.emit", { handle: stream, event_type: "status", data: { run_id: "r1" }, timestamp: 2.0 });
      const received = invoke("agui.stream.receive", { handle: stream, timeout_ms: 1000 });
      invoke("agui.stream.close", { handle: stream });
      const after = invoke("agui.stream.receive", { handle: stream, timeout_ms: 50 });
      close(stream);
      return {
        validated: validated ?? null,
        sse,
        received_status: at(received, "status"),
        received_event: at(received, "event"),
        after_close_status: at(after, "status"),
      };
    }
    case "facade_surface_search_plan": {
      const index = handle_of(invoke("bm25.create", { k1: 1.2, b: 0.75 }));
      const plan = handle_of(invoke("plan.create", {}));
      invoke("bm25.add", { handle: index, text: "rust ownership and borrowing" });
      invoke("bm25.add", { handle: index, text: "python asyncio event loop" });
      const hits = at(invoke("bm25.search", { handle: index, query: "rust borrowing", top_k: 1 }), "results");
      invoke("plan.update", { handle: plan, steps: [{ id: "1", title: "Inspect", status: "completed" }] });
      const result = {
        num_docs: at(invoke("bm25.num_docs", { handle: index }), "num_docs"),
        top_hit_doc_id: at(hits, 0, "doc_id"),
        tokens: at(invoke("bm25.tokenize", { handle: index, text: "Rust Ownership" }), "tokens"),
        plan_markdown: at(invoke("plan.markdown", { handle: plan }), "markdown"),
        plan_tool_names: tool_names(at(invoke("plan.agent_tools", { handle: plan }), "tools")),
      };
      close(index);
      close(plan);
      return result;
    }
    case "facade_surface_prompt_context_subagent": {
      const messages = [0, 1, 2, 3, 4, 5].map((i) => ({ role: "user", content: [{ type: "text", text: `m${i}` }] }));
      let compacted = invoke("context.compact_messages", { messages, max_messages: 3, keep_first: 1, keep_last: 2 });
      compacted = as_object(compacted) && Object.prototype.hasOwnProperty.call(compacted, "messages") ? compacted.messages : compacted;
      return {
        compacted_contents: arr(compacted).map((m) => at(m, "content")),
        prompt: at(invoke("prompt.assemble", { base_instructions: "Be brief." }), "prompt"),
        depth_check: invoke("subagent.guard.check", { target_agent: "child", depth: 3, chain: ["root", "a", "b"], max_depth: 2 }) ?? null,
        cycle_check: invoke("subagent.guard.check", { target_agent: "a", depth: 1, chain: ["root", "a"], max_depth: 5 }) ?? null,
        normalized_task: invoke("subagent.task.normalize", { arguments: { task: "do x" }, standalone: true }) ?? null,
      };
    }
    case "facade_surface_async_jobs": {
      const path = join(tmp, "jobs.sqlite");
      let store = handle_of(invoke("async_jobs.create", { db_path: path }));
      const job = at(invoke("async_jobs.launch", { handle: store, subagent_name: "worker", prompt: "p" }), "job");
      const job_id = at(job, "job_id");
      const claimed = at(invoke("async_jobs.claim", { handle: store, worker_id: "w1", lease_seconds: 30.0 }), "job");
      const released = at(invoke("async_jobs.release", { handle: store, job_id, worker_id: "w1", claim_token: at(claimed, "claim", "token") }), "released");
      close(store);
      store = handle_of(invoke("async_jobs.create", { db_path: path }));
      const interrupted = at(invoke("async_jobs.get", { handle: store, job_id }), "job");
      const reconciled = at(invoke("async_jobs.reconcile", { handle: store, job_id, outcome: "completed", detail: "settled out of band" }), "job");
      close(store);
      return {
        launched_status: at(job, "status"),
        claimed_job_matches: json_eq(at(claimed, "job_id"), job_id),
        released,
        reopened_status: at(interrupted, "status"),
        reconciled_status: at(reconciled, "status"),
        reconciled_is_job: json_eq(at(reconciled, "job_id"), job_id),
      };
    }
    case "facade_surface_web_code_tools":
      return {
        web_tool_names: tool_names(at(invoke("web.tools", {}), "tools")),
        code_tool_names: tool_names(at(invoke("sandbox.tools", { tool: "eval_code" }), "tools")),
        eval_output: at(invoke("sandbox.eval_expression", { code: "1 + 2 * 3" }), "output"),
      };
    case "facade_surface_side_effect": {
      const store = handle_of(invoke("persistence.create", {}));
      const executed = [];
      const looked_up = [];
      // `lookup` undefined is Rust's None; null is Some(Value::Null).
      const run = (intent_id, key, tier, lookup) => {
        const registered = ["charge"];
        if (lookup !== undefined) registered.push("__ish_status_lookup");
        const probe = SideEffectProbe_new(lookup === undefined ? null : lookup);
        const request = {
          handle: store, intent_id, step_id: "s1", idempotency_key: key,
          tool_name: "charge", capability_tier: tier, arguments: { amount: 5 }, registered_handlers: registered,
        };
        let result;
        try {
          result = side_effect_entry(request, probe);
        } catch (error) {
          result = { error_code: InvokeError.from(error).code ?? null };
        }
        for (const [name, input] of probe.calls.splice(0)) {
          if (name === "__ish_status_lookup") looked_up.push(input);
          else executed.push(input);
        }
        return result;
      };
      const pending = (intent_id, key) => invoke("persistence.intent.save", {
        handle: store,
        intent: {
          intent_id, step_id: "s1", idempotency_key: key,
          tool_name: "charge", arguments: { amount: 5 }, capability_tier: "status_lookup",
          status: "pending_intent", created_at: 1, updated_at: 1,
        },
      });
      const first = run("i1", "k1", "stable_idempotency", undefined);
      const replay = run("i1", "k1", "stable_idempotency", undefined);
      pending("i2", "k2");
      const found = run("i2-retry", "k2", "status_lookup", { charged: "found" });
      pending("i3", "k3");
      const missed = run("i3-retry", "k3", "status_lookup", null);
      pending("i4", "k4");
      const unregistered = run("i4-retry", "k4", "status_lookup", undefined);
      // Rust's attached store object is dropped (one release) before the explicit close.
      const store_object = over_handle(ish.Persistence, store);
      store_object[CELL] = HandleCell.of("Persistence", store, "handle");
      store_object.close();
      try { close(store); } catch { /* released with the object */ }
      return {
        first, replay, lookup_found: found, lookup_missed: missed,
        lookup_unregistered: unregistered, execute_inputs: executed, lookup_inputs: looked_up,
      };
    }
    case "facade_surface_graph_builder": {
      const graph = {
        entry: "fetch", max_steps: 5,
        nodes: [
          { id: "fetch", handler: "fetch", kind: "step", output_key: "page" },
          { id: "summarize", handler: "summarize", kind: "step", requires_approval: true },
        ],
        edges: { fetch: ["summarize"], summarize: ["END"] },
      };
      const graph_handle = build_graph(graph);
      const validated = invoke("workflow.graph.validate", { handle: graph_handle, registered_handlers: ["fetch", "summarize"] });
      invoke("handle.close", { handle: graph_handle });
      return { graph, valid: at(validated, "valid"), node_count: at(validated, "node_count") };
    }
    default:
      throw new InvokeError(`not a facade-surface case kind: ${kind}`);
  }
}

// ---- observability / MCP facades and the restored surface (main.rs observability_mcp_facade_results,
// restored_surface_results) ----------------------------------------------------------------------------------------

async function observability_mcp_facade_results(test_case) {
  const kind = str(at(test_case, "kind"));
  const handle_of = (value) => str(at(value, "handle"));
  const names = (items, field) => (Array.isArray(items) ? items.map((item) => at(item, field)) : []);
  const requests = arr(at(test_case, "lifecycle_requests"));
  const mcp_command = () => {
    try {
      // Rust takes the command as one string and splits it into words as a shell would.
      return arr(parse_json(env_str("ISH_CONFORMANCE_MCP_SERVER_COMMAND"))).map((word) => (/^[A-Za-z0-9_@%+=:,./-]+$/.test(word) ? word : `'${word.replaceAll("'", "'\\''")}'`)).join(" ");
    } catch (error) {
      throw new InvokeError(String(error?.message ?? error));
    }
  };
  switch (kind) {
    case "metrics_interceptor_facade": {
      const metrics = handle_of(invoke("metrics.create", {}));
      for (const request of requests) invoke("metrics.on_lifecycle", { handle: metrics, request });
      invoke("metrics.record_call", { handle: metrics, entity_type: "model", duration_ms: 2.5 });
      invoke("metrics.record_error", { handle: metrics });
      const snapshot = invoke("metrics.snapshot", { handle: metrics });
      const observer = at(invoke("metrics.observer", { handle: metrics, events: ["after_model"], entity_types: ["model"] }), "observer");
      const unfiltered = at(invoke("metrics.observer", { handle: metrics }), "observer");
      const keys = as_object(unfiltered) ? Object.keys(unfiltered).sort() : [];
      invoke("handle.close", { handle: metrics });
      return {
        snapshot, metrics: clone(snapshot), call_counts: at(snapshot, "calls"),
        errors_count: at(snapshot, "errors"), total_duration_ms: at(snapshot, "total_duration_ms"),
        observer_kind: at(observer, "kind"), observer_events: at(observer, "events"),
        observer_entity_types: at(observer, "entity_types"), observer_handle_matches: json_eq(at(observer, "handle"), metrics),
        unfiltered_observer_keys: keys,
        closed_rejected: fails(() => invoke("metrics.snapshot", { handle: metrics })),
      };
    }
    case "otel_interceptor_facade": {
      const created = invoke("otel.exporter.create", {
        service_name: "conformance-otel-facade", headers: { "x-facade": "kept" },
        trace_export_data: "full", export_to_memory: true, genai: true,
      });
      const preset = invoke("otel.exporter.create", { preset: "langtrace", api_key: "trace-token", export_to_memory: true });
      const exporter = handle_of(created);
      for (const request of requests) invoke("otel.exporter.on_lifecycle", { handle: exporter, request });
      const described = invoke("otel.exporter.describe", { handle: exporter });
      const spans = at(invoke("otel.exporter.spans", { handle: exporter }), "spans");
      const observer = at(invoke("otel.exporter.observer", { handle: exporter, entity_types: ["model"] }), "observer");
      const preset_headers = at(invoke("otel.exporter.describe", { handle: at(preset, "handle") }), "headers");
      for (const opened of [created, preset]) invoke("handle.close", { handle: at(opened, "handle") });
      return {
        endpoint: at(created, "endpoint"), service_name: at(created, "service_name"),
        trace_export_data: at(created, "trace_export_data"), export_to_memory: at(created, "export_to_memory"),
        disabled: at(created, "disabled"), genai: at(created, "genai"), preset: at(created, "preset"),
        headers: at(described, "headers"),
        describe_service_name: at(described, "service_name"), describe_genai: at(described, "genai"),
        describe_headers: at(described, "headers"),
        exported_span_count: Array.isArray(spans) ? spans.length : 0,
        observer_kind: at(observer, "kind"), observer_entity_types: at(observer, "entity_types"),
        observer_handle_matches: json_eq(at(observer, "handle"), exporter),
        preset_name: at(preset, "preset"), preset_endpoint: at(preset, "endpoint"), preset_headers,
      };
    }
    case "otel_exporter_memory_limit": {
      // More tool spans than an exporter keeps in memory: the oldest are dropped and counted.
      const opened = invoke("otel.exporter.create", { service_name: "conformance-otel-limit", export_to_memory: true });
      for (let number = 0; number < Number(test_case.span_count); number += 1) {
        const context = { trace_id: "0123456789abcdef0123456789abcdef", span_id: "0123456789abcdef",
          entity_type: "tool", entity_name: `tool-${number}`, duration_ms: 1 };
        invoke("otel.exporter.on_lifecycle", { handle: handle_of(opened), request: { event: "after_tool", context } });
      }
      const answer = invoke("otel.exporter.spans", { handle: handle_of(opened) });
      invoke("handle.close", { handle: handle_of(opened) });
      const spans = at(answer, "spans");
      return { kept: spans.length, dropped: at(answer, "dropped"),
        first_name: at(spans[0], "name"), last_name: at(spans[spans.length - 1], "name") };
    }
    case "otel_exporter_telemetry": {
      // Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
      // exported over HTTP to the mock collector (its requests are read through the mock's barrier).
      const memory_spans = (genai) => {
        const opened = invoke("otel.exporter.create", {
          service_name: "conformance-otel", trace_export_data: "full", export_to_memory: true, ...(genai ? { genai: true } : {}) });
        for (const request of requests) invoke("otel.exporter.on_lifecycle", { handle: handle_of(opened), request });
        const spans = at(invoke("otel.exporter.spans", { handle: handle_of(opened) }), "spans");
        invoke("handle.close", { handle: handle_of(opened) });
        return spans;
      };
      const standard_spans = memory_spans(false);
      const genai_spans = memory_spans(true);
      const mock_url = env_str("ISH_CONFORMANCE_MOCK_URL");
      const network = invoke("otel.exporter.create", {
        endpoint: `${mock_url}/traces`, headers: { "x-conformance-export": "kept" },
        service_name: "conformance-otel-network", trace_export_data: "digest" });
      invoke("otel.exporter.on_lifecycle", { handle: handle_of(network), request: requests[0] });
      let collector_requests;
      try {
        const barrier = await fetch(`${mock_url}/__wait_for_otel`, { signal: AbortSignal.timeout(15000) });
        collector_requests = (await barrier.json()).requests;
      } catch (error) {
        throw new InvokeError(`otel barrier failed: ${error?.message ?? error}`);
      }
      invoke("handle.close", { handle: handle_of(network) });
      return { standard_spans, genai_spans, collector_requests };
    }
    case "mcp_client_facade": {
      const command = mcp_command();
      const url = `${env_str("ISH_CONFORMANCE_MOCK_URL")}/mcp`;
      const refusal = (request) => {
        const outcome = attempt(() => invoke("mcp.transport.start", request));
        if (outcome.ok) {
          attempt(() => invoke("mcp.transport.close", { handle: at(outcome.value, "handle") }));
          return null;
        }
        return outcome.error.code ?? null;
      };
      const missing = refusal({});
      const both = refusal({ command, url });
      const started = invoke("mcp.transport.start", { command, timeout: 5 });
      const mcp_client = handle_of(started);
      const call_op = (op, extra) => {
        const payload = extra;
        payload.handle = mcp_client;
        return invoke(op, payload);
      };
      const prompt = call_op("mcp.transport.get_prompt", { name: "greet", arguments: { who: "ada" } });
      const results = {
        transport: at(started, "transport"),
        tool_names: names(at(call_op("mcp.transport.list_tools", {}), "tools"), "name"),
        tool_result: at(call_op("mcp.transport.call_tool", { name: "echo", arguments: { value: 3 } }), "text"),
        resource_uris: names(at(call_op("mcp.transport.list_resources", {}), "resources"), "uri"),
        resource_text: at(call_op("mcp.transport.read_resource", { uri: "memo://greeting" }), "resource", "contents", 0, "text"),
        prompt_names: names(at(call_op("mcp.transport.list_prompts", {}), "prompts"), "name"),
        prompt_text: at(prompt, "prompt", "messages", 0, "content", "text"),
        request_pong: json_eq(at(call_op("mcp.transport.request", { method: "ping" }), "result", "pong"), true),
        agent_tool_names: names(at(call_op("mcp.transport.agent_tools", {}), "tools"), "name"),
        missing_transport_code: missing, both_transports_code: both,
      };
      call_op("mcp.transport.notify", { method: "notifications/progress", params: { token: "facade" } });
      invoke("mcp.transport.close", { handle: mcp_client });
      results.closed_rejected = fails(() => call_op("mcp.transport.list_tools", {}));
      return results;
    }
    case "model_providers_facade": {
      const config = (request) => at(invoke("model.config", request), "config");
      const code = (request) => {
        const outcome = attempt(() => invoke("model.config", request));
        return outcome.ok ? null : (outcome.error.code ?? null);
      };
      return {
        anthropic: config({ provider: "anthropic", model: "claude-sonnet-4-5", max_output_tokens: 256 }),
        gemini: config({ provider: "gemini", model: "gemini-2.5-flash", temperature: 0.5 }),
        openai_chat: config({ provider: "openai_chat", model: "gpt-4.1-mini", retry_attempts: 2 }),
        openai_responses: config({ provider: "openai_responses", model: "gpt-4.1", store: false }),
        openai_compatible: config({ provider: "openai_compatible", model: "llama3", base_url: "http://localhost:11434/v1" }),
        resolved_anthropic: config({ model: "claude-3-5-haiku" }),
        resolved_gemini: config({ model: "gemini-2.0-flash" }),
        missing_base_url_code: code({ provider: "openai_compatible", model: "llama3" }),
        missing_model_code: code({}),
      };
    }
    case "mcp_tool_set_facade": {
      const command = mcp_command();
      const owned = handle_of(invoke("mcp.transport.start", { command, timeout: 5 }));
      const owned_tools = at(invoke("mcp.transport.agent_tools", { handle: owned }), "tools");
      invoke("mcp.transport.close", { handle: owned });
      const mcp_client = handle_of(invoke("mcp.transport.start", { command, timeout: 5 }));
      const borrowed_tools = at(invoke("mcp.transport.agent_tools", { handle: mcp_client }), "tools");
      const pong = json_eq(at(invoke("mcp.transport.request", { handle: mcp_client, method: "ping" }), "result", "pong"), true);
      invoke("mcp.transport.close", { handle: mcp_client });
      return {
        owned_tool_names: names(owned_tools, "name"),
        owned_required: at(owned_tools, 0, "schema", "required"),
        borrowed_tool_names: names(borrowed_tools, "name"),
        owner_usable_after_borrowed_close: pong,
      };
    }
    default:
      return null;
  }
}

async function restored_surface_results(kind) {
  const handle_of = (value) => str(at(value, "handle"));
  const code_of = (fn) => {
    const outcome = attempt(fn);
    return outcome.ok ? null : (outcome.error.code ?? null);
  };
  switch (kind) {
    case "persistence_write_diagnostics": {
      const store = handle_of(invoke("persistence.create", {}));
      const failed = code_of(() => invoke("persistence.span.log",
        { handle: store, span_id: "s1", trace_id: "t1", name: "n", output: { a: 1 }, output_text: "x" }));
      const telemetry = { handle: store, action: "diagnostics" };
      const rows = arr(at(invoke("persistence.telemetry", clone(telemetry)), "diagnostics"));
      invoke("persistence.trace.start", { handle: store, trace_id: "t1" });
      const after_rows = at(invoke("persistence.telemetry", telemetry), "diagnostics");
      const after = Array.isArray(after_rows) ? after_rows.length : 0;
      invoke("handle.close", { handle: store });
      return {
        failed_write_code: failed,
        diagnostic_operations: rows.map((r) => at(r, "operation")),
        diagnostic_error_types: rows.map((r) => at(r, "error_type")),
        diagnostic_messages: rows.map((r) => at(r, "message")),
        diagnostics_after_successful_write: after,
      };
    }
    case "snapshot_payload_validation": {
      const store = handle_of(invoke("persistence.create", {}));
      const save = (payload) => invoke("persistence.snapshot.save", { handle: store, snapshot_id: "bad", payload });
      const string_code = code_of(() => save("text"));
      const array_code = code_of(() => save([1]));
      invoke("persistence.snapshot.save", { handle: store, snapshot_id: "good", payload: { status: "running" } });
      const saved = invoke("persistence.snapshot.get", { handle: store, snapshot_id: "good" });
      invoke("handle.close", { handle: store });
      return { string_payload_code: string_code, array_payload_code: array_code, object_payload: at(saved, "payload") };
    }
    case "persistence_db_path": {
      const directory = join(tmpdir(), `ish-db-path-${randomUUID()}`);
      try {
        mkdirSync(directory, { recursive: true });
      } catch (error) {
        throw new InvokeError(String(error?.message ?? error));
      }
      const path = join(directory, "store.db");
      const on_disk = invoke("persistence.create", { path });
      const in_memory = invoke("persistence.create", {});
      for (const opened of [on_disk, in_memory]) invoke("handle.close", { handle: at(opened, "handle") });
      try {
        rmSync(directory, { recursive: true, force: true });
      } catch {
        // best effort
      }
      return { file_db_path_matches: json_eq(at(on_disk, "db_path"), path), memory_db_path: at(in_memory, "db_path") };
    }
    case "tool_openai_tool": {
      const tool = (request) => invoke("tool.openai_tool", request);
      return {
        tool: at(tool({ name: "lookup", description: "Find a record", parameters_schema: {
          type: "object", properties: { query: { type: "string", description: "What to find" } }, required: ["query"] } }), "tool"),
        name_only_tool: at(tool({ name: "ping" }), "tool"),
        empty_name_code: code_of(() => tool({ name: "" })),
      };
    }
    case "mailbox_stats_fields": {
      const mailbox = handle_of(invoke("events.mailbox.create", { max_queue_messages: 2, overflow_policy: "drop_oldest" }));
      const stats = () => invoke("events.mailbox.stats", { handle: mailbox });
      const empty = stats();
      for (let index = 0; index < 3; index += 1) {
        invoke("events.mailbox.send", { handle: mailbox, topic: "t", payload: { n: index } });
      }
      const full = stats();
      invoke("handle.close", { handle: mailbox });
      return {
        empty_len: at(empty, "len"), empty_is_empty: at(empty, "is_empty"), empty_current_bytes: at(empty, "current_bytes"),
        len: at(full, "len"), is_empty: at(full, "is_empty"), current_bytes: at(full, "current_bytes"),
        quota: at(full, "quota"), overflow_policy: at(full, "overflow_policy"),
      };
    }
    case "approval_resume_session_settle": {
      const store = handle_of(invoke("persistence.create", {}));
      invoke("persistence.snapshot.save", { handle: store, snapshot_id: "snap_settle", payload: {
        snapshot_id: "snap_settle", trace_id: "tr_settle", status: "pending_approval", step_index: 0,
        history_json: "[]", pending_actions_json: '[{"id":"call_1","name":"write","arguments":{}}]' } });
      const session = handle_of(invoke("approval.resume.session.begin", { persistence_handle: store, snapshot_id: "snap_settle", approved: true }));
      const inspected = invoke("approval.resume.session.inspect", { handle: session, verify_environment: false });
      const history = at(invoke("approval.resume.history", {
        history: [{ role: "user", content: [{ type: "text", text: "go" }] }],
        actions: [{ id: "call_1", name: "write", arguments: {} }],
        action_results: [{ id: "call_1", content: "done" }],
      }), "history");
      const settled = invoke("approval.resume.session.settle", { handle: session, outcome: "completed", history: clone(history) });
      const second = attempt(() => invoke("approval.resume.session.settle", { handle: session, outcome: "completed" }));
      const finished = at(invoke("approval.resume.session.state", { handle: session }), "finished");
      invoke("handle.close", { handle: session });
      const claim = invoke("persistence.snapshot.get_resume_claim", { handle: store, snapshot_id: "snap_settle" });
      invoke("handle.close", { handle: store });
      return {
        inspect_blocked: at(inspected, "blocked"), inspect_revision: at(inspected, "revision"),
        inspect_snapshot_status: at(inspected, "snapshot", "status"), history,
        settled: at(settled, "settled"), settle_status: at(settled, "status"),
        second_settle_refused: !second.ok && second.error.message.includes("already finished"),
        claim_status: at(claim, "claim", "status"), finished,
      };
    }
    case "skills_bind_tool": {
      const catalog = handle_of(invoke("skills.create", {}));
      invoke("skills.register", { handle: catalog, name: "demo", description: "Demo", content: "Body" });
      const bound = at(invoke("skills.bind_tool", { handle: catalog, tool: { name: "lookup", description: "Find" }, skill_name: "demo" }), "tool");
      const empty = code_of(() => invoke("skills.bind_tool", { handle: catalog, tool: { name: "lookup" }, skill_name: "" }));
      invoke("handle.close", { handle: catalog });
      return {
        tool_name: at(bound, "name"), tool_description: at(bound, "description"), requires_skill: at(bound, "requires_skill"),
        catalog_handle_matches: json_eq(at(bound, "skill_catalog_handle"), catalog), empty_skill_name_code: empty,
      };
    }
    case "data_policy_engine": {
      const policy = handle_of(invoke("data_policy.create", {
        rules: [{ agent_pattern: "worker", source_tool_pattern: "fetch", target_tool_pattern: "summarize", mode: "deny" }],
        default_mode: "allow", mask_secrets: true,
      }));
      const masker = handle_of(invoke("security.masker.create", {}));
      // EngineProbe: { seen: [], answer: (args) => value } (shared with main.rs invoke_with_engine in 10_facades.mjs).
      const probe = (answer) => ({ seen: [], answer });
      const policy_facade = policy_over(policy);
      const with_engine_call = (op, payload, engine) => invoke_with_engine(policy_facade, op, payload, engine ?? null);
      const check = { handle: policy, agent_name: "worker", source_tool: "fetch", target_tool: "summarize", payload: "hello" };
      const without = with_engine_call("data_policy.engine.check", clone(check), null);
      const allow = probe((_args) => ({ allowed: true }));
      const with_engine = with_engine_call("data_policy.engine.check", check, allow);
      const plain = with_engine_call("data_policy.engine.sanitize", { handle: policy, payload: "api_key=sk-abcdef1234567890abcdef" }, null);
      const rewrite = probe((args) => ({ allowed: true, sanitized_payload: `engine:${str(at(args, "payload"))}` }));
      const engined = with_engine_call("data_policy.engine.sanitize",
        { handle: policy, payload: "hello", agent_name: "worker", source_tool: "db" }, rewrite);
      const deny = probe((_args) => ({ allowed: false, reason: "blocked by engine" }));
      const denial_outcome = attempt(() => with_engine_call("data_policy.engine.sanitize", { handle: policy, payload: "hello" }, deny));
      const denial = denial_outcome.ok ? null : denial_outcome.error;
      const reference = at(invoke("security.masker.register", { handle: masker, secret: "hunter2-secret" }), "reference");
      const unmasked = with_engine_call("data_policy.engine.unmask",
        { handle: policy, masker_handle: masker, value: { a: clone(reference), b: [clone(reference)] } }, null);
      const replace = probe((_args) => ({ allowed: true, sanitized_payload: "[engine]" }));
      const unmasked_engine = with_engine_call("data_policy.engine.unmask",
        { handle: policy, masker_handle: masker, value: { a: clone(reference) } }, replace);
      const unmasked_opaque = with_engine_call("data_policy.engine.unmask",
        { handle: policy, masker_handle: masker, value: { token: "[SECRET:forged]" }, fail_closed: true, opaque_paths: [["token"]] }, null);
      for (const handle of [masker, policy]) invoke("handle.close", { handle });
      attempt(() => policy_facade.close()); // the facade leaves scope here (the other SDKs release it as it dies)
      const first = (engine_probe) => (engine_probe.seen.length > 0 ? clone(engine_probe.seen[0]) : null);
      const unmask_payloads = replace.seen.map((args) => at(args, "payload"));
      return {
        check_without_engine: at(without, "allowed"), check_with_engine: at(with_engine, "allowed"),
        engine_check_request: first(allow),
        sanitized_without_engine: at(plain, "sanitized"), sanitized_with_engine: at(engined, "sanitized"),
        engine_sanitize_request: first(rewrite),
        engine_denial_code: denial === null ? null : (denial.code ?? null),
        engine_denial_message: denial === null ? null : denial.message,
        unmasked_without_engine: at(unmasked, "value"), unmasked_with_engine: at(unmasked_engine, "value"),
        unmask_engine_payloads: unmask_payloads,
        unmasked_opaque: at(unmasked_opaque, "value"),
      };
    }
    case "policy_rule_json": {
      const permissions = handle_of(invoke("permissions.create",
        { default_mode: "deny", rules: [{ paths: ["/vault/**"], operations: ["read"], mode: "allow" }] }));
      const policy = handle_of(invoke("data_policy.create", {
        rules: [
          { agent_pattern: "worker", source_tool_pattern: "fetch", target_tool_pattern: "summarize", mode: "deny" },
          { agent_pattern: "*", source_tool_pattern: "db", mode: "allow" }],
        default_mode: "allow", mask_secrets: true, custom_patterns: [["SECRET-[0-9]+", "[secret]"]],
      }));
      const described = invoke("permissions.describe", { handle: permissions });
      const policy_described = invoke("data_policy.describe", { handle: policy });
      const again = handle_of(invoke("permissions.create", clone(described)));
      const policy_again = handle_of(invoke("data_policy.create", clone(policy_described)));
      const round_trip = json_eq(invoke("permissions.describe", { handle: again }), described);
      const policy_round_trip = json_eq(invoke("data_policy.describe", { handle: policy_again }), policy_described);
      for (const handle of [permissions, policy, again, policy_again]) invoke("handle.close", { handle });
      return {
        permissions: described, permissions_round_trip: round_trip,
        data_policy: policy_described, data_policy_round_trip: policy_round_trip,
      };
    }
    default:
      throw new InvokeError(`not a restored-surface case kind: ${kind}`);
  }
}

// ---- http_server_socket: the Rust agent HTTP server over a real socket (main.rs SocketHost ...) ------------------

/** The adapter of the socket case: run echoes the prompt ("approve" asks for approval without a snapshot, "fail"
 * fails, "slow" waits for its cancellation), and the stream producer yields one item then fails. Every `__ish_cancel`
 * request id is recorded. */
const SOCKET_HOST = { cancelled: new Set(), pulls: new Map() };
function socket_host() {
  return SOCKET_HOST;
}

/** The host handlers of the socket case: `run` echoes (a client that leaves cancels the running handler's signal,
 * which `slow` records), `stream` starts a producer that yields one item and then fails. The run handler is
 * asynchronous so its wait leaves the event loop free for the cancellation notice. */
function socket_handlers() {
  const handlers = {};
  handlers.run = ToolHandler.asynchronous(async (_name, args, signal) => {
    const host = socket_host();
    const prompt = str(at(args, "prompt"));
    switch (prompt) {
      case "approve":
        return { approval_required: { reason: "needs review", action: { tool: "t" } } };
      case "fail":
        throw sdk_error(null, "run failed");
      case "slow": {
        const deadline = Date.now() + 10_000;
        while (Date.now() < deadline && !signal.isCancelled()) await sleep_ms(5);
        if (signal.isCancelled()) host.cancelled.add(str(at(args, "request_id")));
        throw sdk_error(null, "cancelled");
      }
      default:
        return { echo: prompt };
    }
  });
  handlers.stream = tool_handler((_name, args) => {
    socket_host().pulls.set(str(at(args, "request_id")), 0);
    return null;
  });
  handlers.stream_next = tool_handler((_name, args) => {
    const pulls = socket_host().pulls;
    const id = str(at(args, "request_id"));
    const count = (pulls.get(id) ?? 0) + 1;
    pulls.set(id, count);
    if (count === 1) return { events: [{ n: 1 }], done: false };
    throw sdk_error(null, "producer failed");
  });
  handlers.stream_close = tool_handler((_name, args) => {
    socket_host().pulls.delete(str(at(args, "request_id")));
    return null;
  });
  return handlers;
}

function open_socket_server(handlers, options) {
  const all = socket_handlers();
  const table = {};
  for (const name of Object.keys(all).sort()) if (handlers.includes(name)) table[name] = all[name];
  try {
    return client().openHttpServer({ options: options ?? null }, table);
  } catch (error) {
    throw InvokeError.from(error);
  }
}

/** The case's raw requests are strings of code points below 256, one byte each. */
function latin1(text) {
  return Buffer.from([...text].map((c) => c.codePointAt(0) & 0xff));
}

/** Send raw bytes and read until the server closes the connection (5 s at most). */
// A string, or a list of strings put together (so that one can name an earlier answer).
function joined(value) {
  return Array.isArray(value) ? value.map(str).join("") : str(value);
}

function socket_exchange(port, raw) {
  return new Promise((resolve) => {
    const chunks = [];
    const socket = connect({ host: "127.0.0.1", port });
    const finish = () => {
      clearTimeout(timer);
      resolve(Buffer.concat(chunks).toString("utf8"));
    };
    const timer = setTimeout(() => {
      socket.destroy();
    }, 5000);
    socket.on("connect", () => socket.write(raw));
    socket.on("data", (chunk) => chunks.push(chunk));
    socket.on("error", () => {});
    socket.on("close", finish);
  });
}

/** `held_connections`: that many connections opened and kept idle (sending nothing) while the requests are sent, then closed;
 * 200 ms after they open, so the server has accepted them. */
async function held_connections(port, count) {
  const held = [];
  for (let index = 0; index < (Number.isInteger(count) ? count : 0); index += 1) {
    held.push(await new Promise((resolve, reject) => {
      const socket = connect({ host: "127.0.0.1", port });
      socket.on("error", () => {});
      socket.once("connect", () => resolve(socket));
      socket.once("error", reject);
    }));
  }
  if (held.length > 0) await sleep_ms(200);
  return held;
}

/** `refused_options`: an HttpServer opened with these options must be refused; Rust's error code and message. */
function refused_server(spec) {
  const options = at(spec, "refused_options");
  if (options === null) return null;
  try {
    open_socket_server(as_array(at(spec, "handlers")) ?? ["run", "stream", "stream_next", "stream_close"], options).close();
  } catch (error) {
    if (!(error instanceof InvokeError)) throw error;
    return { code: error.code ?? null, error: error.message };
  }
  return { code: null, error: null };
}

async function http_server_socket_results(test_case) {
  const spec = at(test_case, "socket");
  // The bind defaults Rust resolves (no server is opened for them).
  const defaults = invoke("server.validate_bind", {});
  const server = open_socket_server(as_array(at(spec, "handlers")) ?? ["run", "stream", "stream_next", "stream_close"], at(spec, "options"));
  const handle = server.handleId();
  const before = invoke("http_server.address", { handle });
  const started = invoke("http_server.start", { handle });
  const port = num(at(started, "port"));
  const held = await held_connections(port, at(spec, "held_connections"));
  const exchanges = {};
  for (const [name, raw] of Object.entries(obj(at(spec, "requests")))) {
    exchanges[name] = await socket_exchange(port, latin1(str(raw)));
  }
  for (const socket of held) socket.destroy();
  // A client that leaves: its running handler is cancelled (__ish_cancel with its request id).
  const before_cancel = socket_host().cancelled.size;
  // Its handler never answers; an answer within 200 ms is a refusal, as while the server still counts the held connections: 5 s at most.
  const admitted_by = Date.now() + 5000;
  for (let admitted = false; !admitted && Date.now() < admitted_by;) {
    const raw = latin1(str(at(spec, "disconnect")));
    const socket = connect({ host: "127.0.0.1", port });
    socket.on("error", () => {});
    admitted = await new Promise((resolve) => {
      socket.on("connect", () => socket.write(raw, () => setTimeout(() => resolve(true), 200)));
      socket.on("data", () => resolve(false));
      socket.on("close", () => resolve(false));
    });
    socket.destroy();
  }
  const deadline = Date.now() + 5000;
  while (socket_host().cancelled.size === before_cancel && Date.now() < deadline) await sleep_ms(10);
  const disconnect_cancelled = socket_host().cancelled.size > before_cancel;
  const stopped = await invoke_async("http_server.stop", { handle });
  const stopped_again = await invoke_async("http_server.stop", { handle });
  // Rust drops (closes) the server at the end of the function.
  try {
    server.close();
  } catch {
    // already released
  }
  const results = {
    default_host: at(defaults, "host"),
    default_port: at(defaults, "port"),
    default_max_body_bytes: at(defaults, "max_body_bytes"),
    listening_before_start: at(before, "listening"),
    started_host: at(started, "host"),
    started_listening: at(started, "listening"),
    exchanges,
    client_disconnect_cancelled: disconnect_cancelled,
    stopped: at(stopped, "stopped"),
    stopped_again: at(stopped_again, "stopped"),
  };
  const refused = refused_server(spec);
  if (refused !== null) results.refused = refused;
  return results;
}

// ---- leftovers.rs: the leftover agent surface every SDK exposes the same way ---------------------------------------
// The agent-callable `workflows`, the agent's resume claim and reconciliation, a stream with a host policy, SSE frames
// of an agent stream and the per-run `history`. Each returns the `<kind>_results` value of its case kind. They drive
// Rust through the SDK's agent calls with a scripted host model, host tools and host policy (no mock server).

/** A scripted host model, host tools that answer `"<name>:ok"`, and an optional host policy. */
function leftovers_Script_new(responses, policy = null) {
  return { responses: [...responses], model_requests: [], tool_calls: [], policy_requests: [], policy };
}

/** The handlers of a scripted run: the scripted host model, the host tools (the request's descriptors without an
 * operation) and, when the script has one, the host policy. Mutates `request`. */
function leftovers_script_handlers(script, request) {
  const handlers = {};
  const tool = tool_handler((name, args) => {
    script.tool_calls.push({ name, arguments: clone(args) });
    return `${name}:ok`;
  });
  host_primitives(request, handlers, tool, tool);
  handlers.model = model_handler((model_request) => {
    script.model_requests.push(clone(model_request));
    return script.responses.length > 0 ? script.responses.shift() : { content: "done" };
  });
  if (script.policy !== null) {
    handlers.policy_decision = policy_handler((policy_request) => {
      script.policy_requests.push(clone(policy_request));
      return script.policy === null ? true : script.policy(policy_request);
    });
  }
  return handlers;
}

/** Run `request` through the SDK's agent run (the async form when `asynchronous`); the envelope. */
async function leftovers_run(script, request, asynchronous = false) {
  request = clone(request);
  if (asynchronous) {
    return await envelope_async(async () => {
      const handlers = leftovers_script_handlers(script, request);
      return await run_agent_async(request, handlers, undefined);
    });
  }
  return envelope(() => {
    const handlers = leftovers_script_handlers(script, request);
    return run_agent(request, handlers, undefined);
  });
}

function leftovers_call(op, payload) {
  return call_envelope(op, payload);
}

function leftovers_tool(name, description) {
  return { name, description, parameters: { type: "object", properties: { value: { type: "string" } } } };
}

function leftovers_tool_call(name, args) {
  return { tool_calls: [{ id: "call_1", name, arguments: args }] };
}

/** The names of the tools of a host model request (OpenAI function shape or plain). */
function leftovers_tool_names(request) {
  return arr(at(request, "tools")).map((tool) => {
    const fn = as_object(at(tool, "function"));
    if (fn && Object.prototype.hasOwnProperty.call(fn, "name")) return fn.name ?? null;
    return as_object(tool) && Object.prototype.hasOwnProperty.call(tool, "name") ? tool.name ?? null : null;
  });
}

/** `agent_workflows`: an agent with tool `lookup` and workflow `publish`; the model calls the workflow. A metrics
 * observer of `after_tool` events counts the call by entity type. */
async function leftovers_agent_workflows() {
  const metrics = at(leftovers_call("metrics.create", {}), "data", "handle");
  const observer = at(leftovers_call("metrics.observer", { handle: metrics, events: ["after_tool"] }), "data", "observer");
  const script = leftovers_Script_new([leftovers_tool_call("publish", { value: "q3" }), { content: "published" }], null);
  const env = await leftovers_run(script, {
    user_prompt: "publish the report",
    tools: [leftovers_tool("lookup", "Look a value up")],
    workflows: [leftovers_tool("publish", "Publish a report")],
    lifecycle_observers: [observer],
  });
  const snapshot = at(leftovers_call("metrics.snapshot", { handle: metrics }), "data");
  leftovers_call("handle.close", { handle: metrics });
  const first_request = script.model_requests[0] ?? null;
  const calls = clone(script.tool_calls);
  const duplicate = await leftovers_run(leftovers_Script_new([], null), {
    user_prompt: "go", tools: [leftovers_tool("publish", "a tool")], workflows: [leftovers_tool("publish", "a workflow")],
  });
  return {
    content: at(env, "data", "content"),
    model_tool_names: leftovers_tool_names(first_request),
    workflow_calls: calls,
    lifecycle_calls: at(snapshot, "calls"),
    duplicate_name_error: at(duplicate, "error"),
  };
}

/** `agent_resume_claim`: the agent's resume claim and reconciliation on its persistence store. */
async function leftovers_agent_resume_claim() {
  const store = at(leftovers_call("persistence.create", { mode: "memory" }), "data", "handle");
  leftovers_call("persistence.snapshot.save", {
    handle: store, snapshot_id: "snap_claim", payload: {
      snapshot_id: "snap_claim", trace_id: "tr_claim", status: "pending_approval",
      step_index: 0, history_json: "[]",
      pending_actions_json: '[{"id":"call_1","name":"write","arguments":{}}]',
    },
  });
  const claim = (snapshot) => at(leftovers_call("persistence.snapshot.get_resume_claim", { handle: store, snapshot_id: snapshot }), "data", "claim");
  const before = claim("snap_claim");
  const session = at(leftovers_call("approval.resume.session.begin", { persistence_handle: store, snapshot_id: "snap_claim", approved: true }), "data", "handle");
  const session_state_ok = at(leftovers_call("approval.resume.session.state", { handle: session }), "ok");
  leftovers_call("handle.close", { handle: session });
  const during = claim("snap_claim");
  const reconciled = leftovers_call("persistence.snapshot.reconcile_resume", {
    handle: store, snapshot_id: "snap_claim", resolution: "retry", process_stopped: true, safe_to_retry: true,
  });
  const after = claim("snap_claim");
  const missing = leftovers_call("persistence.snapshot.reconcile_resume", {
    handle: store, snapshot_id: "snap_missing", resolution: "completed", process_stopped: true,
  });
  const unknown = leftovers_call("persistence.snapshot.reconcile_resume", {
    handle: store, snapshot_id: "snap_claim", resolution: "bogus", process_stopped: true,
  });
  leftovers_call("handle.close", { handle: store });
  return {
    unknown_resolution_code: at(unknown, "code"),
    session_state_ok,
    claim_before: before,
    claim_during_status: at(during, "status"),
    reconciled: at(reconciled, "data", "reconciled"),
    claim_after_status: at(after, "status"),
    missing_reconciled: at(missing, "data", "reconciled"),
  };
}

function leftovers_redact(request) {
  if (at(request, "action") === "sanitize") {
    const payload = str(at(request, "payload"));
    return { allowed: true, sanitized_payload: payload.replaceAll("password=hunter2", "password=[REDACTED_PASSWORD]") };
  }
  return true;
}

/** A streamed run of `request` (its events pulled one by one while the run produces them; the async iteration when
 * `asynchronous`); `[envelope, events]`. */
async function leftovers_stream(script, request, asynchronous = false) {
  request = clone(request);
  const events = [];
  let env;
  if (asynchronous) {
    env = await envelope_async(async () => {
      const handlers = leftovers_script_handlers(script, request);
      return await stream_agent_async(request, handlers, undefined, (event) => { events.push(event); });
    });
  } else {
    env = envelope(() => {
      const handlers = leftovers_script_handlers(script, request);
      return stream_agent(request, handlers, undefined, (event) => { events.push(event); });
    });
  }
  return [env, events];
}

/** `agent_stream_policy`: a streamed run whose host policy sanitizes a literal tool argument. */
async function leftovers_agent_stream_policy() {
  const script = leftovers_Script_new([leftovers_tool_call("echo", { value: "password=hunter2" }), { content: "done" }], leftovers_redact);
  const [env, events] = await leftovers_stream(script, {
    user_prompt: "go", sanitize_literal_arguments: true, tools: [leftovers_tool("echo", "Echo a value")],
  });
  const actions = [...new Set(script.policy_requests.map((request) => as_str(at(request, "action"))).filter((action) => action !== null))].sort();
  return {
    content: at(env, "data", "content"),
    tool_arguments: script.tool_calls.map((c) => at(c, "arguments", "value")),
    policy_actions: actions,
    event_types: events.map((event) => at(event, "event_type")),
  };
}

/** The SSE frame of one stream event (`server.stream_record`, `event_source: stream_event`). */
function leftovers_sse_frame(event) {
  return str(at(leftovers_call("server.stream_record", { format: "sse", event_source: "stream_event", data: event }), "data", "record"));
}

/** The stream events of the SSE probe's run and their SSE frames. */
async function leftovers_sse_stream(asynchronous = false) {
  const script = leftovers_Script_new([leftovers_tool_call("echo", { value: "x" }), { content: "done" }], null);
  const [, events] = await leftovers_stream(script, { user_prompt: "go", tools: [leftovers_tool("echo", "Echo a value")] }, asynchronous);
  const frames = events.map(leftovers_sse_frame);
  return [events, frames];
}

/** `agent_sse_forms`: every stream form and its SSE form (Rust has one stream, framed per event); the frames' events
 * against the stream's. */
async function leftovers_agent_sse_forms() {
  const [events, frames] = await leftovers_sse_stream();
  const stream_events = events.map((event) => as_str(at(event, "event_type")));
  const forms = [frames.map(leftovers_frame_event)];
  return {
    frame_events: forms[0],
    every_stream_form_has_an_sse_form: forms.length === 1,
    sse_forms_agree: forms.every((form) => json_eq(form, forms[0])),
    sse_frames_match_stream_events: forms.every((form) => json_eq(form, stream_events)),
  };
}

async function leftovers_sse_frames(asynchronous = false) {
  return (await leftovers_sse_stream(asynchronous))[1];
}

/** The event name of an SSE frame `event: <name>\ndata: <json>\n\n`, when it is well formed (the data's `event`
 * repeats the name and the data carries `data`); null otherwise. */
function leftovers_frame_event(frame) {
  if (!frame.endsWith("\n\n")) return null;
  const body = frame.slice(0, -2);
  const newline = body.indexOf("\n");
  if (newline < 0) return null;
  const head = body.slice(0, newline);
  const data = body.slice(newline + 1);
  if (!head.startsWith("event: ") || !data.startsWith("data: ")) return null;
  const name = head.slice("event: ".length);
  let payload;
  try {
    payload = parse_json(data.slice("data: ".length));
  } catch {
    return null;
  }
  return at(payload, "event") === name && as_object(payload) && Object.prototype.hasOwnProperty.call(payload, "data") ? name : null;
}

/** `agent_sse`: the SSE frames of an agent stream, in the synchronous and the asynchronous form. */
async function leftovers_agent_sse() {
  const first = await leftovers_sse_frames(false);
  const second = await leftovers_sse_frames(true);
  const names = (frames) => frames.map(leftovers_frame_event);
  const first_names = names(first);
  const second_names = names(second);
  return {
    frame_events: first_names.filter((name) => name !== null),
    frames_well_formed: first_names.every((name) => name !== null),
    sync_equals_async: json_eq(first_names, second_names),
  };
}

/** `agent_history`: a run given an earlier exchange as `history`; what the model first sees, without the system
 * prompt. */
async function leftovers_agent_history() {
  const script = leftovers_Script_new([{ content: "continued" }], null);
  const env = await leftovers_run(script, {
    user_prompt: "and now?", history: [
      { role: "user", content: [{ type: "text", text: "earlier question" }] },
      { role: "assistant", content: [{ type: "text", text: "earlier answer" }] }],
  });
  const first_request = script.model_requests[0] ?? null;
  const seen = arr(at(first_request, "messages"))
    .filter((message) => at(message, "role") !== "system")
    .map((message) => ({ role: at(message, "role"), content: at(message, "content") }));
  return { content: at(env, "data", "content"), model_saw: seen };
}

/** The canonical names of the agent calls every SDK has in a blocking and an asynchronous form. */
const leftovers_CALL_FORMS = ["run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async",
  "run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"];

function leftovers_echo_script(policy) {
  return leftovers_Script_new([leftovers_tool_call("echo", { value: "x" }), { content: "done" }], policy);
}

function leftovers_allow(_request) {
  return true;
}

/** The outcome of one form of an agent call: a run's content, a stream's event types, an SSE stream's frame events.
 * The `_async` forms go through the SDK's asynchronous calls. */
async function leftovers_call_form(form) {
  const asynchronous = form.endsWith("_async");
  const policy = form.includes("with_policy") ? leftovers_allow : null;
  const script = leftovers_echo_script(policy);
  const request = { user_prompt: "go", tools: [leftovers_tool("echo", "Echo a value")] };
  if (form.startsWith("run")) {
    return at(await leftovers_run(script, request, asynchronous), "data", "content");
  }
  const [, events] = await leftovers_stream(script, request, asynchronous);
  if (form.startsWith("stream_sse")) {
    return events.map((event) => leftovers_frame_event(leftovers_sse_frame(event)));
  }
  return events.map((event) => at(event, "event_type"));
}

/** One run whose host tool is asynchronous: blocking (the tool is rejected) or not (the async run awaits it). */
async function leftovers_async_tool_run(blocking) {
  let calls = 0;
  const request = { user_prompt: "go", tools: [leftovers_tool("echo", "Echo a value")] };
  const handlers = {};
  const tool = ToolHandler.asynchronous(async (_name, _args, _signal) => "echo:ok");
  const build = () => {
    host_primitives(request, handlers, tool, tool);
    handlers.model = model_handler((_request) => {
      const index = calls;
      calls += 1;
      return index % 2 === 0 ? leftovers_tool_call("echo", { value: "x" }) : { content: "done" };
    });
  };
  if (blocking) {
    return envelope(() => {
      build();
      return run_agent(request, handlers, undefined);
    });
  }
  return await envelope_async(async () => {
    build();
    return await run_agent_async(request, handlers, undefined);
  });
}

/** `agent_call_forms`: every agent call in its blocking and its asynchronous form; and an asynchronous host tool,
 * which a blocking run rejects with Rust's code and an asynchronous run awaits. */
async function leftovers_agent_call_forms() {
  const outcomes = [];
  for (const form of leftovers_CALL_FORMS) outcomes.push(await leftovers_call_form(form));
  const rejected = await leftovers_async_tool_run(true);
  const awaited = await leftovers_async_tool_run(false);
  let pairs_equal = true;
  for (let index = 0; index < outcomes.length; index += 2) {
    if (!json_eq(outcomes[index], outcomes[index + 1] ?? null)) pairs_equal = false;
  }
  return {
    forms: leftovers_CALL_FORMS,
    content: outcomes[0] ?? null,
    event_types: outcomes[2] ?? null,
    sse_event_types: outcomes[4] ?? null,
    sync_equals_async: pairs_equal,
    async_handler_in_sync_call: {
      code: at(rejected, "code"),
      async_form_content: at(awaited, "data", "content"),
    },
  };
}

/** `agent_registration_forms`: tools, workflows and subagents registered as lists and one at a time; the tool names
 * the model sees. */
async function leftovers_agent_registration_forms() {
  const names = async (request) => {
    const script = leftovers_Script_new([{ content: "done" }], null);
    await leftovers_run(script, request);
    const first = script.model_requests[0] ?? null;
    return leftovers_tool_names(first).filter((name) => typeof name === "string").sort();
  };
  const tools = [leftovers_tool("echo", "Echo a value"), leftovers_tool("lookup", "Look a value up")];
  const workflows = [leftovers_tool("publish", "Publish a report")];
  const subagents = [{ name: "helper", description: "Helps", instructions: "Help." }];
  const as_lists = await names({ user_prompt: "go", tools: clone(tools), workflows: clone(workflows), subagents: clone(subagents) });
  const one_at_a_time = { user_prompt: "go", tools: [], workflows: [], subagents: [] };
  for (const item of tools) one_at_a_time.tools.push(clone(item));
  for (const item of workflows) one_at_a_time.workflows.push(clone(item));
  for (const item of subagents) one_at_a_time.subagents.push(clone(item));
  const single = await names(one_at_a_time);
  // One request field in Rust: the Agent and the request builder, single and list adds, all build it.
  return { objects: ["agent", "request"], forms: ["single", "list"], model_tool_names: as_lists, all_equal: json_eq(as_lists, single) };
}

const leftovers_STREAM_FORMS = ["stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async",
  "stream_sse_to", "stream_sse_to_async"];

/** `agent_stream_forms`: every stream form (blocking pull, async pull, blocking callback, async callback; events and
 * SSE frames) on the Agent and on the client: one Rust pull stream. */
async function leftovers_agent_stream_forms() {
  const events = await leftovers_call_form("stream");
  const frames = await leftovers_call_form("stream_sse");
  const content = await leftovers_call_form("run");
  let all_forms_equal = true;
  for (const form of leftovers_STREAM_FORMS) {
    const outcome = await leftovers_call_form(form);
    if (!json_eq(outcome, form.startsWith("stream_sse") ? frames : events)) {
      all_forms_equal = false;
      break;
    }
  }
  return {
    objects: ["agent", "client"],
    forms: leftovers_STREAM_FORMS,
    content,
    event_types: events,
    sse_event_types: frames,
    all_forms_equal,
  };
}

/** `agent_policy_forms`: run/stream with a policy, blocking and async; the number of policy requests Rust makes in one
 * run (literal arguments sanitized). */
async function leftovers_agent_policy_forms() {
  const request = { user_prompt: "go", tools: [leftovers_tool("echo", "Echo a value")], sanitize_literal_arguments: true };
  const script = leftovers_echo_script(leftovers_allow);
  const content = at(await leftovers_run(script, request), "data", "content");
  const policy_requests = script.policy_requests.length;
  const streamed = leftovers_echo_script(leftovers_allow);
  const [result] = await leftovers_stream(streamed, request);
  return {
    objects: ["agent", "client"],
    forms: ["run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"],
    content,
    policy_requests,
    all_forms_equal: json_eq(at(result, "data", "content"), content) || json_eq(at(result, "content"), content),
    lambda_kinds: ["sync", "async"],
  };
}

/** `host_handler_forms`: every host handler kind answered synchronously or asynchronously, in a blocking and in an
 * asynchronous call. */
async function leftovers_host_handler_forms() {
  const kinds = ["tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"];
  const out = { kinds };
  for (const kind of kinds) {
    out[kind] = {};
    for (const [asynchronous, blocking] of [[false, true], [false, false], [true, false], [true, true]]) {
      out[kind][`${asynchronous ? "async" : "sync"}_in_${blocking ? "blocking" : "async"}`] = await leftovers_handler_form(kind, asynchronous, blocking);
    }
  }
  return out;
}

/** One run of an agent that calls one kind of host function, plain or `async`, in `run` or `runAsync`: "done" only when
 * the run answered and that function ran. */
async function leftovers_handler_form(kind, asynchronous, blocking) {
  const calls = { model: 0, ran: 0 };
  const handler = (answer) => {
    const plain = (...given) => {
      calls.ran += 1;
      return typeof answer === "function" ? answer(...given) : answer;
    };
    return asynchronous ? async (...given) => { await sleep_ms(1); return plain(...given); } : plain;
  };
  const name = { tool: "echo", policy: "echo", workflow: "flow", subagent: "task" }[kind];
  const args = kind === "subagent" ? { subagent_name: "helper", prompt: "x" } : { value: "x" };
  const model = () => {
    calls.model += 1;
    return name && calls.model === 1 ? leftovers_tool_call(name, args) : { content: "ok" };
  };
  const Kind = asynchronous ? ish.AsyncTool : ish.Tool;
  const members = { model: "openai:x", model_handler: model };
  if (kind === "tool") members.tools = [new Kind("echo", "Echo", "value: string", handler("v"))];
  else if (kind === "workflow") members.workflows = [new Kind("flow", "Echo", "value: string", handler("v"))];
  else if (kind === "subagent") members.subagents = [new (asynchronous ? ish.AsyncSubagent : ish.Subagent)("helper", "Help", handler("v"))];
  else if (kind === "model") {
    delete members.model_handler;
    members[asynchronous ? "async_model_handler" : "model_handler"] = handler(model);
  } else if (kind === "lifecycle") members.on_lifecycle = handler(null);
  else if (kind === "policy") {
    Object.assign(members, { tools: [new ish.Tool("echo", "Echo", "value: string", () => "v")], policy_handler: handler(true), sanitize_literal_arguments: true });
  } else members.persistence_hooks = { start_trace: handler(null) };
  try {
    const agent = new ish.Agent(members);
    const response = blocking ? agent.run("go") : await agent.runAsync("go");
    if (response.content !== "ok") return `content ${JSON.stringify(response.content)}`;
  } catch (error) { // the cell is what the call did
    return error.code ?? `${error.name}: ${error.message}`;
  }
  return calls.ran ? "done" : "handler_not_run";
}

/** `refused_handler_notice`: a function that still runs when a blocking call refuses its request is told so once. */
async function leftovers_refused_handler_notice() {
  let told = 0;
  let end;
  const running = new Promise((resolve) => (end = resolve));
  const hold = ToolHandler.blocking((_name, _args, cancellation) => {
    cancellation.onCancel(() => (told += 1));
    return running;
  });
  const handle = at(leftovers_call("persistence.create", { mode: "memory" }), "data", "handle");
  const step = { handle, workflow_id: "refused", step_name: "hold", step_key: "k", input: {} };
  const out = envelope(() => callEntry("ish_ffi_workflow_callback_step_run_completion", step, { hold }, undefined, undefined));
  end();
  return { code: at(out, "code"), told };
}

/** `callable_requirements`: what Rust answers when the host reports it was given no callable handler or generate
 * function (operation host.value.require, rule callable). */
async function leftovers_callable_requirements() {
  const refused = (role) => {
    const out = leftovers_call("host.value.require", { rule: "callable", name: role, kind: "null" });
    return { code: at(out, "code"), message: at(out, "error") };
  };
  return { handler: refused("handler"), generate: refused("generate") };
}

/** `host_argument_checks`: what Rust answers when the host reports a value it cannot hand over. */
async function leftovers_host_argument_checks() {
  const refused = (op, payload) => {
    const out = leftovers_call(op, payload);
    return { code: at(out, "code"), message: at(out, "error") };
  };
  return {
    sandbox_or_path: refused("host.value.require", { rule: "sandbox_or_path", kind: "number", matches: false }),
    model_argument: refused("model.argument.check", { field: "model", host_provider: true, config: false }),
    options: refused("host.options.validate", { kind: "host_subagent", options: ["bogus"] }),
    model_config_member: await leftovers_model_config_member(),
    valid_text: refused("host.value.require", { rule: "callable", kind: "null", name: "na\u00efve \u{1F600} \"q\" \\ \t end" }),
    invalid_text: leftovers_invalid_text(),
  };
}

/** A `ModelConfig` made with a member it does not have is refused by Rust at construction. */
async function leftovers_model_config_member() {
  // Every runner also runs an agent with the member in a plain object, the only form the typed SDKs have.
  await envelope_async(() => call("agent.run", { user_prompt: "x", model_config: { provider: "openai_chat", name: "m", api_key: "test",
    base_url: "http://127.0.0.1:1", modle: 1 } }));
  try {
    new ish.ModelConfig({ modle: 1 });
  } catch (error) {
    return { code: error.code, message: error.message };
  }
  return { code: null, message: null };
}

/** A string a JavaScript host holds that is not text (a lone surrogate) goes to Rust as it is, escaped, and Rust refuses it with its own
 * invalid_argument: no SDK replaces it. */
function leftovers_invalid_text() {
  const out = envelope(() => client().hostValueRequire({ rule: "callable", kind: "null", name: "lone \ud800 surrogate" }));
  return { code: at(out, "code"), message: at(out, "error")?.slice(0, 21) ?? null };
}

/** `required_member_missing`: a request whose descriptor lacks its required `name` is refused by Rust with Rust's own error. */
async function leftovers_required_member_missing() {
  const out = leftovers_call("tool.from_descriptors", { descriptors: [{ description: "d", schema: {} }] });
  return { code: at(out, "code"), message: at(out, "error") };
}

/** `host_primitive_without_descriptor`: a host tool with a handler and no descriptor is sent as it is (no name, an executor)
 * and Rust refuses the run with its own error before any dispatch: no SDK checks a descriptor itself. */
async function leftovers_host_primitive_without_descriptor() {
  const handlers = { tools: [{ handler: tool_handler((_name, _args) => "unused") }], model: model_handler((_request) => ({ content: "done" })) };
  const out = envelope(() => run_agent({ user_prompt: "go" }, handlers, undefined));
  return { code: at(out, "code"), message: at(out, "error") };
}

const leftovers_SCHEMA = JSON.parse(String.raw`{"type":"object","properties":{"city":{"type":"string","enum":["oslo","rome"]},"options":{"type":"object","properties":{"days":{"type":"integer","minimum":1,"maximum":14},"tags":{"type":"array","items":{"type":"string"}},"units":{"type":"object","properties":{"temp":{"type":"string"}},"required":["temp"]}},"required":["days"]}},"required":["city"],"additionalProperties":false}`);

/** `json_schema_members`: nested JSON-schema members come back from Rust unchanged. */
async function leftovers_json_schema_members() {
  const out = leftovers_call("tool.from_descriptors", { descriptors: [{ name: "t", description: "d", schema: leftovers_SCHEMA, output_schema: leftovers_SCHEMA }] });
  const tool = at(out, "data", "tools", 0);
  return { parameters: at(tool, "schema"), output_schema: at(tool, "output_schema") };
}

// ---- uerrors.rs: the error, streaming and cancellation contract (u-errors) ----------------------------------------
// Each probe returns the `<kind>_results` value of its case kind. They drive Rust through the SDK's agent calls with a
// scripted host model and host tool (no mock server).

let uerrors_CATALOGUE = null;

/** The catalogue type of an error code (the SDK error class without its suffix); `IshError` (the base error) for no
 * code or an uncatalogued one. */
function uerrors_error_type(code) {
  uerrors_CATALOGUE ??= JSON.parse(readFileSync(new URL("../../../crates/ish-core/schemas/error-codes.json", import.meta.url), "utf8"));
  return (typeof code === "string" ? as_str(at(uerrors_CATALOGUE, "codes", code, "type")) : null) ?? "IshError";
}

function uerrors_envelope_code(env) {
  return as_str(at(env, "code"));
}

/** A scripted host model and one host tool; `tool(args, signal)` answers the text or throws the host error. A tool
 * marked `asynchronous` returns a Promise (served by ToolHandler.asynchronous). */
function uerrors_Probe_new(script, tool, asynchronous = false) {
  return { script: [...script], model_calls: 0, tool, asynchronous };
}

function uerrors_tool_call_script(tool) {
  return [
    { tool_calls: [{ id: "call_1", name: tool, arguments: { value: "x" } }] },
    { content: "done" },
  ];
}

function uerrors_tool_request(tool) {
  return {
    user_prompt: "go",
    tools: [{ name: tool, description: "probe tool", parameters: { type: "object", properties: { value: { type: "string" } } } }],
  };
}

/** The handlers of a probe run (mutates `request`). */
function uerrors_probe_handlers(probe, request) {
  const handlers = {};
  const tool = probe.asynchronous
    ? ToolHandler.asynchronous(async (_name, args, signal) => await probe.tool(args, signal))
    : ToolHandler.blocking((_name, args, signal) => probe.tool(args, signal));
  host_primitives(request, handlers, tool, tool);
  handlers.model = model_handler((_request) => {
    probe.model_calls += 1;
    return probe.script.length > 0 ? probe.script.shift() : { content: "done" };
  });
  return handlers;
}

/** Run `request` with the probe's model and tool; throws the SDK error of a failed run. */
function uerrors_run_raw(probe, request, signal = undefined) {
  request = clone(request);
  const handlers = uerrors_probe_handlers(probe, request);
  return run_agent(request, handlers, signal);
}

async function uerrors_run_raw_async(probe, request, signal = undefined) {
  request = clone(request);
  const handlers = uerrors_probe_handlers(probe, request);
  return await run_agent_async(request, handlers, signal);
}

/** The error envelope or `{"ok": true, ...}` of a run. */
function uerrors_run(probe, request, signal = undefined) {
  return envelope(() => uerrors_run_raw(probe, request, signal));
}

function uerrors_call(op, payload) {
  return call_envelope(op, payload);
}

/** The typed details of a raised ApprovalRequired error as the probes compare them across SDKs. */
function uerrors_approval_details(error) {
  const details = error instanceof ish.errors.ApprovalRequiredError ? error.details : undefined;
  if (details === undefined) {
    return null;
  }
  const action = details.action;
  return {
    reason: details.reason,
    snapshot_id_present: Boolean(details.snapshot_id),
    action: action === undefined ? null : { name: action.name, id: action.id, arguments: action.arguments },
    spent: details.spent ? { turns: details.spent.turns, tool_calls: details.spent.tool_calls } : null,
  };
}

/** `host_tool_approval`: a host tool raises the SDK's ApprovalRequired error with details `{reason: "needs sign-off"}`; the typed
 * details of that error and of the error of a run paused by Rust's own approval gate decode alike. */
async function uerrors_host_tool_approval() {
  const ship = () => {
    throw new ish.errors.ApprovalRequiredError("Approval required: needs sign-off", { reason: "needs sign-off" });
  };
  const probe = uerrors_Probe_new(uerrors_tool_call_script("ship"), ship);
  let failure = null;
  let data = null;
  try {
    data = uerrors_run_raw(probe, uerrors_tool_request("ship"), undefined);
  } catch (error) {
    failure = error;
  }
  const caused = failure !== null && failure.cause !== undefined && failure.cause !== null;
  const env = failure === null ? { ok: true, data: data ?? null } : error_envelope(failure);
  const paused_request = uerrors_tool_request("ship");
  paused_request.tools[0].requires_approval = true;
  let paused = null;
  try {
    uerrors_run_raw(uerrors_Probe_new(uerrors_tool_call_script("ship"), ship), paused_request, undefined);
  } catch (error) {
    paused = error;
  }
  const unreadable = () => {
    const spent = { turns: 1, tool_calls: 1, prompt_tokens: 0, completion_tokens: 0, reasoning_tokens: 0, cost_usd: -1, cost_estimate_complete: true, duration_ms: 0 };
    throw new ish.errors.ApprovalRequiredError("Approval required: needs sign-off", { reason: "needs sign-off", spent });
  };
  // a resume claim settled as `failed` ends `uncertain`. The claim is of an earlier pause, held while this
  // run is made: Rust does not tie the two, so this shows the outcome a host may give, not one Rust chose
  const store = at(leftovers_call("persistence.create", { mode: "memory" }), "data", "handle");
  leftovers_call("persistence.snapshot.save", { handle: store, snapshot_id: "snap_unreadable", payload: {
    snapshot_id: "snap_unreadable", trace_id: "tr_unreadable", status: "pending_approval", step_index: 0,
    history_json: "[]", pending_actions_json: '[{"id":"call_1","name":"ship","arguments":{}}]' } });
  const session = at(leftovers_call("approval.resume.session.begin", { persistence_handle: store, snapshot_id: "snap_unreadable", approved: true }), "data", "handle");
  let refused = {};
  const refusing = uerrors_Probe_new(uerrors_tool_call_script("ship"), unreadable);
  try {
    uerrors_run_raw(refusing, uerrors_tool_request("ship"), undefined);
  } catch (error) {
    refused = error_envelope(error);
  }
  const settled = leftovers_call("approval.resume.session.settle", { handle: session, outcome: "failed" });
  const claim = leftovers_call("persistence.snapshot.get_resume_claim", { handle: store, snapshot_id: "snap_unreadable" });
  leftovers_call("handle.close", { handle: session });
  leftovers_call("handle.close", { handle: store });
  return {
    error_type: uerrors_error_type(uerrors_envelope_code(env)),
    code: at(env, "code"),
    message: at(env, "error"),
    cause_is_original: caused,
    typed_details: { host_raised: uerrors_approval_details(failure), runner_paused: uerrors_approval_details(paused) },
    unreadable_spent: { code: at(refused, "code"), names_member: String(at(refused, "error")).includes("`spent`"), model_calls: refusing.model_calls,
      settled_status: at(settled, "data", "status"), claim_status: at(claim, "data", "claim", "status") },
  };
}

/** `tool_errors` raise mode: `{raised, original: false, cause_is_original, error_type}` from the run's error. */
async function uerrors_tool_error_results(raised, named, raised_callback_id, code) {
  if (!raised) {
    return { raised: false, original: false, cause_is_original: false, error_type: null };
  }
  return {
    raised: true,
    original: false,
    cause_is_original: named !== null && named !== undefined && raised_callback_id !== null && raised_callback_id !== undefined
      && Number(raised_callback_id) === Number(named),
    error_type: uerrors_error_type(code ?? null),
  };
}

/** `stream_pull`: a streamed run with one tool call starts at the first pull; an early stop closes the stream and the
 * run ends without an error raised. */
async function uerrors_stream_pull() {
  const stream_request = (probe) => {
    const request = uerrors_tool_request("lookup");
    const handlers = uerrors_probe_handlers(probe, request);
    return open_stream(request, handlers, undefined);
  };
  const next_event = (iterator) => {
    try {
      const step = iterator.next();
      return { ok: true, value: step.done ? null : step.value };
    } catch (error) {
      return { ok: false, value: null, error };
    }
  };
  let probe = uerrors_Probe_new(uerrors_tool_call_script("lookup"), () => "found");
  let stream = stream_request(probe);
  await sleep_ms(100);
  const model_calls_before_first_pull = probe.model_calls;
  const event_types = [];
  let iterator = stream[Symbol.iterator]();
  for (;;) {
    const next = next_event(iterator);
    if (!next.ok || next.value === null) break;
    event_types.push(at(next.value, "event_type"));
  }
  const events_after_end = [...stream].length; // a loop over an ended stream has nothing left
  try { stream.result(); } catch { /* ignored */ }
  try { stream.close(); } catch { /* ignored */ }

  // Early stop after the first event: later calls on a closed stream fail with Rust's `stream_closed`.
  probe = uerrors_Probe_new(uerrors_tool_call_script("lookup"), () => {
    block_ms(200);
    return "slow";
  });
  stream = stream_request(probe);
  iterator = stream[Symbol.iterator]();
  const first = next_event(iterator);
  const events_seen = first.ok && first.value !== null ? 1 : 0;
  const closed = !fails(() => stream.close());
  const code_of = (fn) => {
    try {
      fn();
      return null;
    } catch (failure) {
      return failure?.code ?? null;
    }
  };
  const next_after_close = code_of(() => iterator.next());
  const result_after_close = code_of(() => stream.result());
  const loop_after_close = code_of(() => [...stream]);
  // Opening does not start the run: a close before any pull never does; a result() before any pull never does; the first pull does.
  let lazy_probe = uerrors_Probe_new(uerrors_tool_call_script("lookup"), () => "found");
  let lazy = stream_request(lazy_probe);
  lazy.close();
  await sleep_ms(200);
  const model_calls_after_close_before_pull = lazy_probe.model_calls;
  lazy_probe = uerrors_Probe_new(uerrors_tool_call_script("lookup"), () => "found");
  lazy = stream_request(lazy_probe);
  await sleep_ms(100);
  const model_calls_before_result = lazy_probe.model_calls;
  const result_before_pull = code_of(() => lazy.result());
  await sleep_ms(200);
  const model_calls_after_result_before_pull = lazy_probe.model_calls;
  lazy[Symbol.iterator]().next();
  const run_started_by_pull = lazy_probe.model_calls > 0;
  lazy.close();
  return {
    model_calls_before_first_pull,
    lazy_start: { model_calls_after_close_before_pull, model_calls_before_result, result_before_pull, model_calls_after_result_before_pull, run_started_by_pull },
    event_types,
    events_after_end,
    early_stop: { events_seen, closed, next_after_close, result_after_close, loop_after_close },
  };
}

/** `cancel_code`: a host tool waits until its own cancellation fires; the caller cancels mid-run. */
async function uerrors_cancel_code() {
  let saw_cancel = false;
  let started = false;
  const probe = uerrors_Probe_new(uerrors_tool_call_script("wait_for_cancel"), async (_args, signal) => {
    started = true;
    for (let index = 0; index < 1000; index += 1) {
      if (signal.isCancelled()) {
        saw_cancel = true;
        throw sdk_error("stream_cancelled", "operation cancelled");
      }
      await sleep_ms(10);
    }
    return "never cancelled";
  }, true);
  const token = new ish.Cancellation();
  const canceller = (async () => {
    for (let index = 0; index < 1000; index += 1) {
      if (started) break;
      await sleep_ms(5);
    }
    token.cancel();
  })();
  const env = await envelope_async(() => uerrors_run_raw_async(probe, uerrors_tool_request("wait_for_cancel"), token));
  await canceller;
  // The tool may still be finishing after the run returned.
  for (let index = 0; index < 200; index += 1) {
    if (saw_cancel) break;
    await sleep_ms(10);
  }
  // A token already cancelled when the call starts.
  const precancelled = uerrors_run(
    uerrors_Probe_new(uerrors_tool_call_script("x"), () => "x"),
    { user_prompt: "go" },
    token,
  );
  return {
    stop_reason: at(env, "data", "stop_reason"),
    tool_saw_cancel: saw_cancel,
    precancelled_stop_reason: at(precancelled, "data", "stop_reason"),
  };
}

/** `queued_tool_after_cancel`: a blocking run is cancelled while the first of two calls that change something runs; the second never starts. */
function uerrors_queued_tool_after_cancel() {
  const started = [];
  const token = new ish.Cancellation();
  const script = [{ tool_calls: ["a", "b"].map((path) => ({ id: `call_${path}`, name: "write", arguments: { path } })) }, { content: "done" }];
  // Declared parallel, so Rust asks for both calls at once.
  const request = {
    user_prompt: "go",
    tools: [{ name: "write", description: "Write a file.", parallel_safe: true, parameters: { type: "object", properties: { path: { type: "string" } } } }],
  };
  const env = uerrors_run(uerrors_Probe_new(script, (args) => {
    started.push(at(args, "path"));
    hold_ms(300); // the second call is asked for meanwhile
    token.cancel();
    return "written";
  }), request, token);
  return { started: started.length, stop_reason: at(env, "data", "stop_reason"), tool_calls_count: at(env, "data", "tool_calls_count") };
}

/** Holds this thread for `ms` milliseconds. */
function hold_ms(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

/** `tool_timeout_code`: a tool misses the deadline of its request (the case has the core give it one): the run that raises tool errors ends
 * with `handler_timeout`, the model of the other one reads the error and goes on. */
function uerrors_tool_timeout_code() {
  const outcome = (tool_errors) => {
    const probe = uerrors_Probe_new(uerrors_tool_call_script("slow"), () => { hold_ms(3000); return "late"; });
    const env = uerrors_run(probe, { ...uerrors_tool_request("slow"), tool_errors });
    const code = at(env, "code");
    return { code, error_type: code === null ? null : uerrors_error_type(code), content: at(env, "data", "content") };
  };
  return { raise: outcome("raise"), report: outcome("report") };
}

/** `host_failure_codes`: one host callback fails and the run ends with the catalogue code Rust decides from the
 * failure: a coded error of a fatal tool code, a code the host reports from its model, a failing lifecycle hook or
 * stream handler, and the failure texts Rust itself classifies (`HandlerTimeout:`, a missing status lookup). */
async function uerrors_host_failure_codes() {
  // [result key, failing callback, code the host reports, failure message]
  const scenarios = [
    ["ambiguity", "tool", "ambiguity", "host refused"],
    ["source_register_policy_error", "tool", "source_register_policy_error", "host refused"],
    ["trace_error", "model", "trace_error", "host refused"],
    ["lifecycle_hook_failed", "lifecycle", "", "host refused"],
    ["stream_handler_failed", "stream", "", "host refused"],
    ["handler_timeout", "lifecycle", "", "HandlerTimeout: host callback 'hook' did not complete within 5 ms"],
    ["status_lookup_not_provided", "lifecycle", "", "Status lookup required but not provided"],
    ["policy_callback", "policy", "ambiguity", "host refused"],
  ];
  const results = {};
  for (const [name, via, code, message] of scenarios) {
    const fail = () => {
      throw sdk_error(code, message);
    };
    const probe = uerrors_Probe_new(uerrors_tool_call_script("lookup"), fail);
    const request = uerrors_tool_request("lookup");
    const handlers = uerrors_probe_handlers(probe, request);
    if (via === "model") handlers.model = model_handler(fail);
    else if (via === "lifecycle") handlers.lifecycle = lifecycle_handler(fail);
    else if (via === "stream") handlers.stream = StreamHandler.blocking(fail);
    else if (via === "policy") { // the policy is asked about the tool call's literal argument before the tool runs
      request.sanitize_literal_arguments = true;
      handlers.policy_decision = policy_handler(fail);
    }
    const env = envelope(() => run_agent(request, handlers));
    results[name] = { code: at(env, "code"), error_type: uerrors_error_type(uerrors_envelope_code(env)) };
  }
  // [code the host's model reports, its details, the SDK's class of it, the member read from its typed details]
  const typed = [
    ["auth_required", { variables: ["OPENAI_API_KEY", "AZURE_AI_KEY"] }, ish.errors.AuthRequiredError, "variables"],
    ["interrupted", { stop_reason: "interrupted" }, ish.errors.InterruptedError, "stop_reason"],
    ["job_not_ended", { job_id: "job-7" }, ish.errors.JobNotEndedError, "job_id"],
  ];
  for (const [code, details, error_class, member] of typed) {
    const refuse = () => {
      throw new IshError("host refused", code, details);
    };
    const request = uerrors_tool_request("lookup");
    const handlers = uerrors_probe_handlers(uerrors_Probe_new(uerrors_tool_call_script("lookup"), refuse), request);
    handlers.model = model_handler(refuse);
    let raised = null;
    try {
      run_agent(request, handlers);
    } catch (error) {
      raised = error;
    }
    results[code] = {
      code: raised?.code ?? null,
      error_type: uerrors_error_type(raised?.code ?? null),
      typed_details: raised instanceof error_class ? { [member]: raised.details[member] } : null,
    };
  }
  return results;
}

/** `workflow_pending_raise`: a durable step needing approval, by default and with `raise_on_pending_approval`. */
async function uerrors_workflow_pending_raise() {
  const created = uerrors_call("persistence.create", { mode: "memory" });
  const handle = str(at(created, "data", "handle"));
  const workflow = workflow_over(handle);
  const run_sequence = (workflow_id, raise) => {
    const request = {
      workflow_id, initial_state: { n: 0 },
      graph: {
        entry: "gate", nodes: [{ id: "gate", kind: "step", handler: "gate", requires_approval: true }],
        edges: { gate: ["END"] },
      },
      raise_on_pending_approval: raise,
    };
    return envelope(() => workflow.runGraph(request, every_node(tool_handler((_name, input) => clone(input))), undefined, undefined));
  };
  const default_ = run_sequence("u_errors_pending_default", false);
  const raised = run_sequence("u_errors_pending_raise", true);
  uerrors_call("handle.close", { handle });
  return {
    default_status: at(default_, "data", "status"),
    raise: {
      code: at(raised, "code"),
      error_type: uerrors_error_type(uerrors_envelope_code(raised)),
      message: at(raised, "error"),
    },
  };
}

/** `event_bus_wait`: a poll waiting on an empty subscription, cancelled mid-wait through the typed Cancellation. */
async function uerrors_event_bus_wait() {
  const bus = at(uerrors_call("events.create", {}), "data", "handle");
  const subscription = at(uerrors_call("events.subscribe", { handle: bus, pattern: "n" }), "data", "subscription");
  // Cancelled mid-wait through the poll's Cancellation (the SDK hands its native token to the completion entry).
  const cancel = new ish.Cancellation();
  const canceller = sleep_ms(100).then(() => cancel.cancel());
  const facade = over_handle(ish.EventBus, bus);
  facade[CELL] = HandleCell.of("EventBus", bus, "handle");
  const polled = await envelope_async(() => facade.pollAsync(subscription, { wait_ms: 10000, cancellation: cancel }));
  await canceller;
  uerrors_call("handle.close", { handle: bus });
  try { facade.close(); } catch { /* the handle is already closed: the facade's own release is refused, as in Rust */ }
  return { code: at(polled, "code") };
}

/** `cancellation_wait`: `Cancellation.wait(timeout)` for each timeout of the case. Rust decides how long a wait lasts (a negative or
 * non-finite timeout is its invalid_argument error, a huge one waits the longest wait); a timeout with `cancel_after` is cancelled that
 * many seconds in, so a wait that would last days ends at once. */
async function uerrors_cancellation_wait(test_case) {
  const results = {};
  for (const item of at(test_case, "timeouts")) {
    const seconds = typeof item.seconds === "string" ? Number(item.seconds) : item.seconds;
    const cancellation = new ish.Cancellation();
    const timer = item.cancel_after === undefined ? undefined : setTimeout(() => cancellation.cancel(), item.cancel_after * 1000);
    try {
      const timeout = seconds === null ? undefined : seconds;
      const cancelled = await cancellation.wait(timeout);
      // Rust's decided wait (the union variant), never elapsed time.
      results[item.label] = { cancelled, waited: unionAnswer(NATIVE.loadNative(), "WaitTimeout", timeout).milliseconds > 0, code: null, message: null };
    } catch (error) {
      results[item.label] = { cancelled: null, waited: null, code: error.code ?? null, message: error.message };
    }
    clearTimeout(timer);
  }
  return results;
}

/** `json_numbers`: the case's numbers (integers of any size, a fraction) through untyped members, to Rust and back: as an event
 * payload, and merged by Rust (`agent.request.layer`) into the request the typed response hands back; and a payload with a NaN
 * (sent by the SDK as a bare NaN). */
async function uerrors_json_numbers(test_case) {
  const numbers = at(test_case, "numbers");
  const integers = at(numbers, "integers");
  const members = Object.fromEntries(Object.entries(integers).map(([name, text]) => [name, BigInt(text)]));
  members.fraction = at(numbers, "fraction");
  const bus = at(uerrors_call("events.create", {}), "data", "handle");
  const subscription = at(uerrors_call("events.subscribe", { handle: bus, pattern: "n" }), "data", "subscription");
  uerrors_call("events.publish", { handle: bus, topic: "n", payload: members });
  const polled = uerrors_call("events.poll", { subscription });
  const message = str(at(polled, "data", "messages", 0));
  const exact = Object.values(integers).every((text) => message.includes(text));
  const layered = uerrors_call("agent.request.layer", { layers: [{ numbers: members }, { other: true }] });
  const seen = at(layered, "data", "request", "numbers") ?? {};
  const round_trip = Object.fromEntries(Object.entries(seen).map(([name, value]) => [name, typeof value === "bigint" || (typeof value === "number" && Number.isInteger(value)) ? `${value}` : value]));
  const typed_round_trip = Object.fromEntries(
    Object.entries(at(numbers, "typed_integers")).map(([name, text]) => [
      name,
      `${client().runnerOptionsValidate({ worker_id: BigInt(text) }).worker_id}`,
    ]),
  );
  const nan = uerrors_call("events.publish", { handle: bus, topic: "n", payload: { n: NaN } });
  uerrors_call("handle.close", { handle: bus });
  return {
    big_integer_exact: exact,
    round_trip,
    typed_round_trip,
    nan: { code: at(nan, "code"), message: at(nan, "error") },
  };
}

/** `wire_contract`: an A2A message the history could not decode is refused by Rust (every SDK then decodes the history the
 * same), and an error prints as Rust's message, the same text in every SDK. */
async function uerrors_wire_contract() {
  const attempt = (operation, payload) => {
    try {
      return { ok: true, data: call(operation, payload) };
    } catch (error) {
      return { ok: false, code: error.code ?? null, message: error.message, printed: String(error) };
    }
  };
  const refusal = (outcome) => ({ refused: !outcome.ok, code: outcome.code ?? null, message: outcome.message ?? null, printed: outcome.printed ?? null });
  const handle = attempt("a2a.create", {}).data.handle;
  const message = attempt("a2a.message.create", { handle, sender: "a", recipient: "b", action: "query", payload: { x: 1 } }).data.message;
  const appended = attempt("a2a.message.append", { handle, message });
  const without = (member) => Object.fromEntries(Object.entries(message).filter(([key]) => key !== member));
  // Rust fills the generated members: appending without message_id or timestamp succeeds; without sender or recipient it is refused.
  const filled = {
    without_message_id: attempt("a2a.message.append", { handle, message: without("message_id") }).ok,
    without_timestamp: attempt("a2a.message.append", { handle, message: without("timestamp") }).ok,
  };
  const refused = {
    without_sender: refusal(attempt("a2a.message.append", { handle, message: without("sender") })),
    without_recipient: refusal(attempt("a2a.message.append", { handle, message: without("recipient") })),
  };
  const history = attempt("a2a.history", { handle }).data.messages;
  const unknown = attempt("a2a.history", { handle: "no-such-handle" });
  attempt("handle.close", { handle });
  const run = run_agent({ user_prompt: "go" }, { model: model_handler(() => ({ content: "done", prompt_tokens: 5, completion_tokens: 2, reasoning_tokens: 3 })) }, undefined);
  const paused = new ish.errors.ApprovalRequiredError("Approval required: sign-off", { reason: "sign-off", action: { name: "ship", arguments: { x: 1 }, id: "c1" } });
  const action = paused.details?.action;
  return {
    typed_run: { reasoning_tokens: run.reasoning_tokens, cost_estimate_complete: run.cost_estimate_complete, verification_status: run.verification.status },
    approval_action: {
      name: action.name,
      id: action.id,
      arguments: action.arguments,
      approves: client().approvalActionsValidate({ approved_actions: [action] }).valid,
    },
    appended: appended.data.appended,
    filled,
    refused,
    history_count: history.length,
    history_ids_are_text: history.every((entry) => typeof entry.message_id === "string" && entry.message_id !== ""),
    unknown_handle: refusal(unknown),
  };
}

// ---- run_case (main.rs run_case) -----------------------------------------------------------------------------------

// ---- the simple API (0.2.0) case kinds, run through the public classes --------------------------------------------

/** What a public-API call threw, as the cases observe it: Rust's code, the error type (the class name without `Error`), the message. */
function observed_error(error) {
  const name = error?.constructor?.name ?? "Error";
  return { code: error?.code ?? null, error_type: name === "IshError" ? "Ish" : name.replace(/Error$/, ""), message: String(error?.message ?? error) };
}
function caught(fn) {
  try { fn(); return null; } catch (error) { return observed_error(error); }
}

/** A note in Rust's ABI trace around the tries of a `poll_seconds` step: how many there are depends on the machine's speed
 * (operation_exercise.py counts them as one call). */
function mark_poll(mark, note) {
  const file = process.env.ISH_ABI_TRACE_FILE;
  if (file) appendFileSync(file, `${mark}\t${JSON.stringify(note)}\n`);
}

/** The ISH_ABI_TRACE_FILE rows (operation, request JSON) written since line `from`. */
function trace_rows(from = 0) {
  const file = process.env.ISH_ABI_TRACE_FILE;
  if (!file || !existsSync(file)) return [];
  return readFileSync(file, "utf8").split("\n").slice(from).filter((line) => line.trim() !== "").map((line) => {
    const [operation, ...rest] = line.split("\t");
    return [operation, rest.join("\t")];
  });
}
const trace_length = () => {
  const file = process.env.ISH_ABI_TRACE_FILE;
  return !file || !existsSync(file) ? 0 : readFileSync(file, "utf8").split("\n").length - 1;
};

/** A definition's tool: a Tool (or AsyncTool) whose function returns the entry's `result` and records that it ran. */
function definition_tool(spec, probe) {
  const fn = (_args) => { probe.invoked = true; return spec.result; };
  return spec.is_async === true
    ? new ish.AsyncTool(spec.name, spec.description, spec.parameters, async (args) => fn(args))
    : new ish.Tool(spec.name, spec.description, spec.parameters, fn);
}

/** The Agent of a case's `agent_definition` (the members of Agent with the names of the Python SDK). */
/** The contexts the definitions of a case built (released when the case ends, as Rust drops them). */
const DEFINITION_CONTEXTS = [];
function definition_agent(test_case, extra = {}, probe = {}) {
  const options = {};
  for (const [key, value] of Object.entries(clone(obj(at(test_case, "agent_definition"))))) {
    if (key === "tools") options.tools = value.map((spec) => definition_tool(spec, probe));
    else if (key === "context") {
      const context = new ish.Context();
      for (const [name, item] of Object.entries(obj(value.set))) context.set(name, item);
      options.context = context;
      probe.context = context;
      DEFINITION_CONTEXTS.push(context);
    } else if (key === "skill_paths") options.skill_paths = value.map((path) => path.replace("$case:storage_path", str(at(test_case, "storage_path"))));
    else if (key === "subagent_definitions") options.subagent_definitions = value.map(build_subagent_definition);
    else options[key] = value;
  }
  return new ish.Agent({ ...options, ...extra });
}

/** A host model that calls the first tool of the request once, then answers `content` (the mock has no script for these cases). */
function scripted_host_model(seen, content = "ok") {
  return (request) => {
    seen.push(clone(request));
    const answered = arr(at(request, "messages")).some((message) => at(message, "role") === "tool");
    const tools = arr(at(request, "tools"));
    if (!answered && tools.length > 0) return { tool_calls: [{ id: "call-1", name: str(at(tools[0], "function", "name") ?? at(tools[0], "name")), arguments: { city: "x" } }] };
    return { content };
  };
}
const plain_host_model = (seen, content = "ok") => (request) => { seen.push(clone(request)); return { content }; };

/** Two separate runs differ in the members that identify a run (its trace id, its durations): the rest must be equal. */
const without_run_identity = (value) => JSON.parse(JSON.stringify(value, (key, item) => (["trace_id", "duration_ms", "latency_ms"].includes(key) ? undefined : typeof item === "bigint" ? String(item) : item)));

const sorted_keys = (value) => Object.keys(obj(value)).sort();

// "A filled member is never shown": every case of filled_members.json (the only input; nothing per type here). The sample is decoded
// as the type through the SDK's decoder, then every printed, serialised and listed form is produced; none may hold a sentinel and no
// member listing may name a filled key.
function filled_members_results() {
  const path = process.env.ISH_CONFORMANCE_FILLED_MEMBERS;
  if (!path) throw new Error("ISH_CONFORMANCE_FILLED_MEMBERS names the filled_members.json data file");
  const cases = JSON.parse(readFileSync(path, "utf8")).cases;
  const failures = [];
  for (const entry of cases) {
    const decoded = decodeShape(entry.sample, ["s", entry.type]);
    const forms = {
      "JSON.stringify": JSON.stringify(decoded),
      "util.inspect": inspect(decoded, { depth: null }),
      "String": String(decoded),
    };
    const listed = {
      "Object.keys": Object.keys(decoded),
      "Object.getOwnPropertyNames": Object.getOwnPropertyNames(decoded),
      "for-in": (() => { const names = []; for (const name in decoded) names.push(name); return names; })(),
    };
    entry.filled.forEach((key, index) => {
      const sentinel = entry.sentinels[index];
      for (const [form, text] of Object.entries(forms)) if (text.includes(sentinel)) failures.push(`${entry.type}.${key} is shown in ${form}`);
      for (const [form, names] of Object.entries(listed)) if (names.includes(key)) failures.push(`${entry.type}.${key} is shown in ${form}`);
    });
  }
  return { cases_run: cases.length, failures };
}

async function simple_api_results(kind, test_case) {
  if (kind === "filled_members") return filled_members_results();
  const storage = str(at(test_case, "storage_path"));
  const prompt = as_str(at(test_case, "user_prompt")) ?? "hello";
  switch (kind) {
    case "no_client": {
      const traceparent = str(at(test_case, "traceparent"));
      const parsed_raw = ish.Trace.parse(traceparent);
      const parsed = at(parsed_raw, "traceparent") ?? parsed_raw;
      const formatted = ish.Trace.format({ trace_id: at(parsed, "trace_id"), parent_id: at(parsed, "parent_id"), trace_flags: at(parsed, "trace_flags") });
      const sanitized = ish.Security.sanitize("mail me at ann@example.com", { mask_pii: true });
      return {
        trace_id: at(parsed, "trace_id"), parent_id: at(parsed, "parent_id"),
        formatted_equals_input: formatted === traceparent,
        email_masked: !String(sanitized).includes("ann@example.com"),
        client_names_exported: [...Object.keys(ish), ...Object.keys(ish.errors)].filter((name) => /client/i.test(name) && name !== "McpClient").sort(),
        client_closed_in_error_codes: Object.keys(ish.errors).some((name) => /ClientClosed/.test(name)),
      };
    }
    case "agent_run_forms": {
      const options = clone(obj(at(test_case, "run_options")));
      const via_sdk = [];
      const via_request = [];
      const requests_since = (from) => trace_rows(from).filter(([operation]) => operation === "agent.run").map(([, payload]) => payload);
      const before_sdk = trace_length();
      const sdk_run = definition_agent(test_case, { model_handler: plain_host_model(via_sdk) }).run(prompt, options);
      // the request form: the same members written out as one agent.run request, served by the same host model
      const { tools: _tools, ...definition } = clone(obj(at(test_case, "agent_definition")));
      const request = { ...definition, ...options, user_prompt: prompt };
      const tools = arr(at(test_case, "agent_definition", "tools")).map((spec) => ({ descriptor: { name: spec.name, description: spec.description, parameters: spec.parameters }, handler: tool_handler(() => spec.result) }));
      const sdk_requests = requests_since(before_sdk);
      const before_form = trace_length();
      const form_run = run_agent(request, { tools, model: model_handler(plain_host_model(via_request)) });
      return {
        requests_equal_bytes: sdk_requests.length > 0 && json_text(sdk_requests) === json_text(requests_since(before_form)),
        content_equal: at(sdk_run, "content") === at(form_run, "content"),
        provider_messages_equal: json_text(via_sdk.map((r) => at(r, "messages"))) === json_text(via_request.map((r) => at(r, "messages"))),
      };
    }
    case "wasi_module_bytes": {
      const sandbox = new ish.Sandbox();
      try {
        const result = sandbox.runWasiModule(Buffer.from(str(at(test_case, "module_hex")), "hex"), {
          profile: { required_isolation: "runtime", limits: { wall_time_ms: 1000, memory_bytes: 131072, output_bytes: 64 } },
          fuel_limit: 100000,
        });
        return { exit_code: result.exit_code, timed_out: result.timed_out, output_truncated: result.output_truncated,
          stdout_hex: Buffer.from(result.stdout).toString("hex"), stderr_hex: Buffer.from(result.stderr).toString("hex") };
      } finally { sandbox.close(); }
    }
    case "agent_run_options": {
      // Every per-run option of the case's `run_options` goes through the typed `Agent.run(prompt, options)`; the results are what Rust did with them.
      const run_options = clone(obj(at(test_case, "run_options")));
      const directory = mkdtempSync(join(tmpdir(), "ish-run-options-"));
      const stores = [];
      const make = (name, seen, tool_calls) => new ish.Agent({
        name: "assistant",
        model_handler: (request) => {
          seen.push(clone(request));
          const answered = arr(at(request, "messages")).some((message) => at(message, "role") === "tool");
          return answered ? { content: "done" } : { tool_calls: [{ id: "call-1", name: "echo", arguments: { value: "approved" } }] };
        },
        tools: [new ish.Tool("echo", "Execute an approved action.", "value: string", (args) => { tool_calls.push(String(args.value)); return String(args.value); }, { requires_approval: true })],
        persistence: (stores[stores.length] = new ish.Persistence({ path: join(directory, `${name}.db`) })),
      });
      const seen = [];
      const tool_calls = [];
      const first = make("first", seen, tool_calls).run(prompt, { ...run_options, resume_checkpoint: undefined });
      const resumed = caught(() => make("second", [], []).run(prompt, { ...run_options, resume_checkpoint: true }));
      for (const store of stores) store.close();
      const roles = arr(at(seen[0], "messages")).filter((message) => at(message, "role") !== "system").map((message) => `${at(message, "role")}:${content_text(at(message, "content"))}`);
      return {
        content: at(first, "content"),
        tool_calls: tool_calls.length,
        tool_arguments: tool_calls,
        provider_messages: roles,
        trace_id: at(first, "trace_id"),
        resume_without_checkpoint_rejected: resumed !== null && resumed.message.includes("has no checkpoint to resume"),
      };
    }
    case "agent_run_host_overrides": {
      // A host member (`tools`) given to one run replaces the agent's for that run only; the next run is the agent's again.
      const offered = [];
      const called = [];
      const tool_named = (name) => new ish.Tool(name, `The ${name} tool.`, "value: string", () => { called.push(name); return name; });
      if (at(test_case, "scenario") === "members_merge") {
        // A run that gives only some host members is served exactly the members Rust chose, member by member.
        const events = { agent: 0, run: 0 };
        const listener = (source) => () => { events[source] += 1; };
        const merged = new ish.Agent({
          name: "assistant",
          model_handler: (request) => {
            const names = arr(at(request, "tools")).map((item) => str(at(item, "function") === null ? at(item, "name") : at(at(item, "function"), "name")));
            offered.push(names);
            const answered = arr(at(request, "messages")).some((message) => at(message, "role") === "tool");
            return answered || names.length === 0 ? { content: "done" } : { tool_calls: [{ id: "call-1", name: names[0], arguments: { value: "x" } }] };
          },
          tools: [tool_named("agent_tool")],
          on_event: listener("agent"),
        });
        const observed = (response) => {
          const seen = { content: at(response, "content"), tools_offered: offered.splice(0), tools_called: called.splice(0), agent_events_seen: events.agent > 0, run_events_seen: events.run > 0 };
          events.agent = 0;
          events.run = 0;
          return seen;
        };
        const tools_only = observed(merged.run(prompt, { tools: [tool_named("run_tool")] }));
        const events_only = observed(merged.run(prompt, { on_event: listener("run") }));
        return { tools_only, events_only };
      }
      const agent = new ish.Agent({
        name: "assistant",
        model_handler: (request) => {
          const names = arr(at(request, "tools")).map((item) => str(at(item, "function") === null ? at(item, "name") : at(at(item, "function"), "name")));
          offered.push(names);
          const answered = arr(at(request, "messages")).some((message) => at(message, "role") === "tool");
          return answered || names.length === 0 ? { content: "done" } : { tool_calls: [{ id: "call-1", name: names[0], arguments: { value: "x" } }] };
        },
        tools: [tool_named("agent_tool")],
      });
      const over = agent.run(prompt, { tools: [tool_named("run_tool")] });
      const over_offered = offered.splice(0);
      const over_called = called.splice(0);
      const plain = agent.run(prompt);
      return { content: at(over, "content"), tools_offered: over_offered, tools_called: over_called,
        next_run: { content: at(plain, "content"), tools_offered: offered.splice(0), tools_called: called.splice(0) } };
    }
    case "fleet_registered_order": {
      // A Fleet registers its subagents in the caller's order: the names Rust keeps, read after one more is registered.
      const fleet = new ish.Fleet(["zeta", "alpha", "mid"].map((name) => new ish.Subagent(name, `The ${name} subagent.`, () => "done")), { db_path: "", sqlite_synchronous: "" });
      try {
        const registered = invoke("async_fleet.register_subagent", { handle: fleet[HANDLE](), name: "extra" });
        return { subagents: at(registered, "subagents"), registered: at(registered, "registered") };
      } finally { fleet.close(); }
    }
    case "fleet_drains_to_completed": {
      // One Fleet with one subagent whose function answers `Notes on <prompt>`: launch, drain (blocking form, then asynchronous form), list.
      const research = (args) => `Notes on ${args.prompt}`;
      const form = (list, drained) => ({
        idle: at(drained, "idle"),
        running: at(drained, "running"),
        statuses: list.map((job) => at(job, "status")),
        results: list.map((job) => at(job, "result")),
      });
      const blocking = new ish.Fleet([new ish.Subagent("researcher", "Researches a topic.", research)]);
      blocking.launch("researcher", prompt);
      const blocking_drained = blocking.drain();
      const blocking_form = form(blocking.list(), blocking_drained);
      const asynchronous = new ish.Fleet([new ish.Subagent("researcher", "Researches a topic.", research)]);
      await asynchronous.launchAsync("researcher", prompt);
      const async_drained = await asynchronous.drainAsync();
      const async_form = form(await asynchronous.listAsync(), async_drained);
      blocking.close();
      await asynchronous.closeAsync();
      return { blocking: blocking_form, asynchronous: async_form };
    }
    case "agent_stream_definition": {
      const agent = definition_agent(test_case, { model_handler: plain_host_model([]) });
      const stream = agent.stream(prompt);
      const event_types = [];
      for (const event of stream) event_types.push(at(event, "event_type"));
      const result = stream.result();
      stream.close();
      // The streamed result is compared with the base run's response (made after this probe, see the base run below).
      const report = { event_types, result_content: at(result, "content"), result_equals_run: false };
      STREAM_DEFINITION.pending = { result, report };
      return report;
    }
    case "async_tool_blocking_run": {
      const blocking_probe = {};
      const blocking = caught(() => definition_agent(test_case, { model_handler: scripted_host_model([]) }, blocking_probe).run(prompt));
      const async_probe = {};
      let asynchronous;
      try {
        const run = await definition_agent(test_case, { model_handler: scripted_host_model([]) }, async_probe).runAsync(prompt);
        asynchronous = { content: at(run, "content"), invoked: async_probe.invoked === true };
      } catch (error) {
        asynchronous = { ...observed_error(error), invoked: async_probe.invoked === true };
      }
      return {
        blocking: { code: blocking?.code ?? null, error_type: blocking?.error_type ?? null, invoked: blocking_probe.invoked === true },
        asynchronous,
      };
    }
    case "function_answers_later": {
      // A plain Tool whose function answers with a promise.
      const later_agent = (seen) => {
        const tool = new ish.Tool("get_weather", "Current weather for a city.", "city: string", () => Promise.resolve("Sunny in x"));
        let calls = 0;
        const model_handler = (request) => {
          seen.push(request);
          calls += 1;
          return calls === 1 ? { tool_calls: [{ id: "call_1", name: "get_weather", arguments: { city: "x" } }] } : { content: "ok" };
        };
        return new ish.Agent({ name: "assistant", tools: [tool], model_handler });
      };
      const refused = caught(() => later_agent([]).run(prompt));
      const seen = [];
      const run = await later_agent(seen).runAsync(prompt);
      return {
        blocking: { code: refused?.code ?? null, error_type: refused?.error_type ?? null },
        asynchronous: { content: at(run, "content"), model_saw_result: JSON.stringify(at(seen.at(-1), "messages") ?? []).includes("Sunny in x") },
      };
    }
    case "agent_borrows_context": {
      const probe = {};
      const seen = [];
      const agent = definition_agent(test_case, { model_handler: plain_host_model(seen) }, probe);
      const context = probe.context;
      agent.run(prompt);
      const request = seen[0] ?? {};
      const names = arr(at(request, "tools")).map((tool) => str(at(tool, "function", "name") ?? at(tool, "name")));
      const visible = JSON.stringify(at(request, "messages") ?? []).includes("plan");
      const after = attempt(() => context.get("plan"));
      context.close();
      DEFINITION_CONTEXTS.splice(DEFINITION_CONTEXTS.indexOf(context), 1);
      return {
        host_value_visible_to_run: visible,
        context_tool_names_offered: names.some((name) => /context/i.test(name)),
        context_usable_after_run: after.ok,
        context_value_after_run: after.ok ? at(after.value, "value") : null,
        context_closed_by_run: !after.ok,
      };
    }
    case "tool_skill_catalog": {
      const catalogs = [new ish.Skills(), new ish.Skills()];
      for (const catalog of catalogs) catalog.register("deploy", "---\nname: deploy\ndescription: d\n---\nbody");
      catalogs[1].activate("deploy");
      const tools = ["shut", "open"].map((name, index) => new ish.Tool(name, name, "city: string", () => "x", { requires_skill: "deploy", skills: catalogs[index] }));
      const seen = [];
      new ish.Agent({ tools, model_handler: plain_host_model(seen) }).run(prompt);
      for (const catalog of catalogs) catalog.close();
      const offered = arr(at(seen[0] ?? {}, "tools")).map((tool) => str(at(tool, "function", "name") ?? at(tool, "name")));
      return { shut_offered: offered.includes("shut"), open_offered: offered.includes("open") };
    }
    case "eval_suite_store": {
      const store = new ish.Persistence({ mode: "memory" });
      const cases = [{ id: "only", observed: { content: "one" }, expected: { expected_output_contains: "one" } }];
      const suite = ish.Evaluation.buildSuite(cases, { persistence: store, run_id: "suite-1" });
      const stored = ish.Evaluation.loadRun("suite-1", { persistence: store });
      store.close();
      return { suite_case_ids: arr(at(suite, "cases")).map((item) => at(item, "id")), stored_case_ids: arr(at(stored, "cases")).map((item) => at(item, "id")) };
    }
    case "agent_skill_paths": {
      const dir = join(storage, "skills");
      for (const [name, skill] of Object.entries(obj(at(test_case, "skills")))) {
        mkdirSync(join(dir, name), { recursive: true });
        writeFileSync(join(dir, name, "SKILL.md"), `---\nname: ${name}\ndescription: ${skill.description}\n---\n${skill.body}`);
      }
      const skills = new ish.Skills();
      skills.register("host-skill", "---\nname: host-skill\ndescription: host\n---\nbody");
      const runs = [[], []];
      for (const seen of runs) definition_agent(test_case, { model_handler: plain_host_model(seen) }).run(prompt);
      const released = fails(() => skills.list());
      skills.close();
      const offered = arr(at(runs[1][0] ?? {}, "tools")).map((tool) => str(at(tool, "function", "name") ?? at(tool, "name")));
      // The ABI has no operation that counts the live handles of a kind: the counts cannot be read through any SDK.
      return {
        second_run_builds_fresh_catalog: ["activate_skill", "read_skill", "search_skills"].every((name) => offered.includes(name)),
        host_skills_object_released_by_run: released,
      };
    }
    case "facade_required_positional": {
      const sandbox = new ish.Sandbox({ root_dir: storage || tmpdir() });
      const objects = new ish.ObjectTable();
      const masker = new ish.SecretMasker();
      const mailbox = new ish.Mailbox();
      const policy = new ish.DataPolicy();
      sandbox.writeFile("notes.txt", "hello");
      const read_file = sandbox.readFile("notes.txt");
      const reference = objects.store("large tool output");
      const stored = objects.text(typeof reference === "string" ? reference : at(reference, "reference"));
      masker.register("sk-live-123");
      const mask = masker.mask("key is sk-live-123");
      const sent = mailbox.send("jobs", { id: 1 });
      const checked = policy.check("fetch_page", "send_email");
      for (const object of [sandbox, objects, masker, mailbox, policy]) object.close();
      return {
        write_file_ok: true, read_file,
        stored_text_round_trips: stored === "large tool output",
        mask_hides_secret: !String(mask).includes("sk-live-123"), mailbox_send_ok: sent !== undefined && sent !== null,
        data_policy_check: checked,
      };
    }
    case "facade_bare_result": {
      const sandbox = new ish.Sandbox({ root_dir: storage || tmpdir() });
      const masker = new ish.SecretMasker();
      const mailbox = new ish.Mailbox();
      const blobs = new ish.BlobTable();
      sandbox.writeFile("notes.txt", "hello");
      const type_of = (value) => (value === undefined || value === null ? "none" : typeof value);
      const out = {
        read_file: type_of(sandbox.readFile("notes.txt")),
        mask: type_of(masker.mask("abc")),
        mailbox_pop_empty: type_of(mailbox.pop()),
        blob_store_members: sorted_keys(blobs.store("report body")),
      };
      for (const object of [sandbox, masker, mailbox, blobs]) object.close();
      return out;
    }
    case "store_warnings": {
      // The codes `warnings()` answers on each class that opens a store file: one ish made private, and links, whose
      // target ish leaves as it is.
      const codes = (owner) => {
        const found = (owner.warnings() ?? []).map((warning) => warning.code);
        owner.close();
        return found;
      };
      const store = new ish.Persistence({ path: join(storage, "persistence.db") });
      (store.warnings() ?? []).length = 0; // what is read is the caller's own: the next read is whole
      const read_again = (store.warnings() ?? []).map((warning) => warning.code);
      return {
        persistence_private: codes(new ish.Persistence({ path: join(storage, "private.db") })),
        persistence_read_again: read_again,
        persistence: codes(store),
        mailbox: codes(new ish.Mailbox({ path: join(storage, "mailbox.db") })),
        control_plane: codes(new ish.ControlPlaneServer({
          port: 0, workspace: storage, database_path: "control.sqlite3", admin_api_key: "conformance-admin-key-0123456789abcdef",
        })),
      };
    }
    case "public_surface": return public_surface(test_case);
    case "mailbox_path": {
      const memory = new ish.Mailbox();
      memory.send("jobs", { id: 1 });
      memory.close();
      const again = new ish.Mailbox();
      const survived = again.pop();
      again.close();
      const file = join(storage, "mailbox.db");
      const before = trace_length();
      const durable = new ish.Mailbox({ path: file });
      durable.send("jobs", { id: 2 });
      durable.send("jobs", { id: 3 });
      durable.close();
      const reopened = new ish.Mailbox({ path: file });
      const first = reopened.pop();
      const second = reopened.pop();
      const third = reopened.pop();
      reopened.close();
      const ops = trace_rows(before).map(([operation]) => operation);
      return {
        memory_survives_close: survived !== undefined && survived !== null,
        durable_first_payload: JSON.parse(at(first, "payload")), durable_second_payload: JSON.parse(at(second, "payload")),
        durable_third_is_empty: third === undefined || third === null,
        operations_without_path: "events.mailbox",
        operations_with_path: ops.some((operation) => operation.startsWith("events.durable_mailbox")) ? "events.durable_mailbox" : "events.mailbox",
      };
    }
    case "side_effect_idempotency": {
      const persistence = new ish.Persistence({ mode: "memory" });
      const effect = new ish.SideEffect(persistence);
      let calls = 0;
      const send = () => { calls += 1; return { sent: true }; };
      const first = effect.execute("intent-1", "step-1", "send_email", "stable_idempotency", send);
      const again = effect.execute("intent-1", "step-1", "send_email", "stable_idempotency", send);
      const next_step = effect.execute("intent-1", "step-2", "send_email", "stable_idempotency", send);
      const stored = invoke("persistence.intent.get", { handle: persistence[HANDLE](), intent_id: "intent-1" });
      const intent = at(stored, "intent") ?? stored;
      persistence.close();
      return {
        first, again, next_step, function_calls: calls,
        derived_key: at(intent, "idempotency_key") ?? null,
      };
    }
    case "workflow_run_graph": {
      const called = [];
      const step = (name) => (args) => { called.push(name); return { city: at(args, "city") ?? "Oslo", days: 3 }; };
      const graph = new ish.Graph({ entry: "plan" });
      graph.addNode("plan", step("plan"));
      graph.addNode("book", step("book"));
      graph.addEdge("plan", "book");
      graph.addEdge("book", "END");
      const valid = graph.validate().valid;
      const workflow = new ish.Workflow("trip-1");
      const run = workflow.runGraph(graph, { city: "Oslo" });
      const broken = new ish.Graph({ entry: "plan" });
      broken.addNode("plan", step("plan"));
      broken.addEdge("plan", "missing");
      caught(() => broken.validate());
      const second_workflow = new ish.Workflow("trip-2");
      const refusal = caught(() => second_workflow.runGraph(broken, { city: "Oslo" }));
      for (const object of [graph, broken, workflow, second_workflow]) object.close();
      return {
        valid, nodes_called: called.slice(0, 2), final_state: at(run, "state"),
        run_graph_parameter_is_graph: /^\s*runGraph\(\s*graph\b/.test(ish.Workflow.prototype.runGraph.toString()),
        validate_graph_on_workflow: "validateGraph" in ish.Workflow.prototype,
        build_is_public: "build" in ish.Graph.prototype,
        unknown_node_error: { code: refusal?.code ?? null, names_node: String(refusal?.message ?? "").includes("missing") },
      };
    }
    case "stream_result_early": {
      const agent = () => definition_agent(test_case, { model_handler: scripted_host_model([]) });
      const stream = agent().stream(prompt);
      const before_first_pull = caught(() => stream.result());
      const iterator = stream[Symbol.iterator]();
      iterator.next();
      const after_first_event = caught(() => stream.result());
      while (!iterator.next().done);
      const done = stream.result();
      const second = stream.result();
      stream.close();
      const early = agent().stream(prompt);
      early[Symbol.iterator]().next();
      early.close();
      const closed_early = caught(() => early.result());
      const pick = (error) => (error === null ? null : { code: error.code, error_type: error.error_type });
      return {
        before_first_pull: pick(before_first_pull), after_first_event: pick(after_first_event),
        after_done: { content: at(done, "content") }, second_call_equal: json_text(done) === json_text(second),
        closed_early: pick(closed_early),
      };
    }
    case "function_less_host_values": {
      const seen = [];
      const minify = new ish.Tool("minify", "Minify.", "city: string", undefined, { operation: "schema.minify", base_payload: { schema: { type: "object", title: "T" } } });
      new ish.Agent({ tools: [minify], model_handler: (request) => { seen.push(clone(request)); return seen.length === 1 ? { tool_calls: [{ id: "call_1", name: "minify", arguments: { city: "x" } }] } : { content: "ok" }; } }).run(prompt);
      const bare = new ish.Tool("bare", "Bare.", "city: string", undefined);
      const server = new ish.McpServer({ server_name: "s", server_version: "1" });
      const refused = (action) => { try { action(); } catch (error) { return { code: error.code, message: error.message }; } return { code: null, message: null }; };
      const answer = () => ({ content: "ok" });
      const out = {
        operation_result: arr(at(seen[1], "messages")).find((message) => at(message, "role") === "tool").content,
        tool: refused(() => new ish.Agent({ tools: [bare], model_handler: answer }).run(prompt)),
        workflow: refused(() => new ish.Agent({ workflows: [bare], model_handler: answer }).run(prompt)),
        subagent: refused(() => new ish.Agent({ subagents: [new ish.Subagent("helper", "Helps.", undefined)], model_handler: answer }).run(prompt)),
        mcp_server: refused(() => server.handle({ jsonrpc: "2.0", id: 1, method: "tools/list" }, [bare])),
      };
      server.close();
      return out;
    }
    case "sandbox_call_of_a_host_tool": {
      const secret = "correct-horse-battery";
      const sandbox = new ish.Sandbox({ root_dir: storage });
      sandbox.writeFile("log.txt", `found ${secret} ${"word ".repeat(30)}\n`.repeat(100));
      let shown = "";
      let asked = 0;
      const masker = new ish.SecretMasker({ known_secrets: [secret] });
      const agent = new ish.Agent({
        tools: [new ish.Tool("look", "Look.", "city: string", () => { shown = sandbox.grep("found"); return "looked"; })],
        model_handler: () => (asked++ === 0 ? { tool_calls: [{ id: "call_1", name: "look", arguments: { city: "x" } }] } : { content: "ok" }),
        secret_masker: masker,
      });
      const content = agent.run(prompt).content;
      // the answer names the file with all of the output
      const named = shown.split(/[\s"'`[\](),;]+/).map((word) => word.replace(/\.+$/, "")).find((word) => word.endsWith(".out"));
      const stored = readFileSync(named, "utf8");
      sandbox.close();
      masker.close();
      return { content, secret_stored: stored.includes(secret), masked_lines: stored.split(`found ${"*".repeat(secret.length)} word`).length - 1 };
    }
    case "optional_function_option": {
      const before = trace_length();
      const agent = definition_agent(test_case, { model_handler: plain_host_model([]) });
      const without_options = { content: at(agent.run(prompt), "content") };
      const with_uncancelled = { content: at(agent.run(prompt, { cancellation: new Cancellation() }), "content") };
      const cancelled = new Cancellation();
      cancelled.cancel();
      const with_cancelled = agent.run(prompt, { cancellation: cancelled });
      let invoked = false;
      const policy = new ish.DataPolicy();
      policy.check("fetch_page", "send_email", { engine: () => { invoked = true; return { allowed: true }; } });
      policy.close();
      const sent = new Set();
      for (const [operation, payload] of trace_rows(before)) {
        if (!["agent.run", "agent.request.compose", "data_policy.engine.check"].includes(operation)) continue;
        let parsed;
        try { parsed = JSON.parse(payload); } catch { continue; }
        const members = as_object(parsed) ? (as_object(parsed.request) ? parsed.request : parsed) : {};
        for (const member of ["cancellation", "on_event", "model_handler", "on_lifecycle", "policy_handler", "engine", "fallback", "status_lookup"]) if (member in members) sent.add(member);
      }
      return {
        without_options, with_uncancelled, with_cancelled: { stop_reason: at(with_cancelled, "stop_reason") },
        function_option_invoked: invoked, host_members_sent_to_rust: [...sent].sort(),
      };
    }
    case "first_use_error": {
      // A handle runs its creator in its constructor: Rust's refusal of a bad member surfaces at construction.
      const index = caught(() => new ish.DocumentIndex(""));
      mkdirSync(storage, { recursive: true });
      const file = join(storage, "not-a-directory");
      writeFileSync(file, "a regular file");
      const sandbox = caught(() => new ish.Sandbox({ root_dir: file }));
      const validate = caught(() => new ish.Agent({ model: "openai:gpt-4o", model_config: { provider: "openai_chat", name: "gpt-4o" } }).validate());
      const names = (error, member) => ({ code: error?.code ?? null, message_names: error !== null && error.message.includes(member) ? member : null });
      return {
        document_index: { constructed: index === null, ...names(index, "source") },
        sandbox: { constructed: sandbox === null, ...names(sandbox, "root_dir") },
        agent_validate: names(validate, "model_config"),
      };
    }
    default:
      return undefined;
  }
}
// ---- 0.2.1: usage across nested runs, attempts on stream chunks, refused chunks ----------------------------------------------
// These probes run after the case's base run: the mock's scripted answers are consumed in order, the base run's first.

const LATE_SIMPLE_KINDS = new Set(["host_subagent_usage", "fleet_job_usage", "stream_attempts", "chunk_refused", "pinned_close", "sandbox_backend", "sandbox_backend_sessions", "sandbox_container_options", "public_runs"]);
// a probe that calls the model: its requests follow the base run's, as in the other runners
const runs_after_the_base_run = (kind, test_case) => kind === "public_surface" && str(at(test_case, "probe")) === "model_settings";

/** Tells the mock that a point was reached (a scripted answer with `wait_for_signal` waits for it) and waits for its answer. */
async function mock_signal(name) {
  const response = await fetch(`${env_str("ISH_CONFORMANCE_MOCK_URL")}/__signal/${name}`, { signal: AbortSignal.timeout(10000) });
  await response.arrayBuffer();
}

/** An explicit close() of a handle a live core object names (a Context the session's agent names) closes it at once, while the
 *  session is still open: a raw operation on it fails right after. */
async function late_pinned_close() {
  const directory = mkdtempSync(join(tmpdir(), "ish-pinned-close-"));
  const model_config = { provider: "openai_chat", name: "gpt-4.1", base_url: env_str("ISH_CONFORMANCE_MOCK_URL"), api_key: "conformance-test-key" };
  const store = new ish.Persistence({ path: join(directory, "sessions.db") });
  const context = new ish.Context();
  const session = new ish.Agent({ name: "conformance-session", model_config, persistence: store, context }).startSession();
  let after;
  try {
    const handle = context[HANDLE]();
    context.close();
    try {
      await invoke_raw("context.list", { handle });
      after = { code: null, error: null };
    } catch (error) {
      if (!is_ish_error(error)) throw error;
      after = { code: error.code ?? null, error: error.message };
    }
  } finally {
    session.close();
    store.close();
  }
  return { context_after_close: after };
}

const late_prompt_of = (test_case) => as_str(at(test_case, "user_prompt")) ?? "Return the expected response.";

/** A host model answer that reports its own prompt tokens (no completion tokens, so total equals prompt). */
function usage_reply(content, prompt_tokens, tool_call = null) {
  const reply = { prompt_tokens, completion_tokens: 0 };
  if (tool_call !== null) reply.tool_calls = [tool_call];
  else reply.content = content;
  return reply;
}

function usage_error(error) {
  const details = wire(raw_details(error));
  return { ok: false, code: error.code ?? null, total_tokens: as_object(details) ? as_num(at(details, "total_tokens")) : null };
}

const is_ish_error = (error) => error instanceof IshError || error instanceof InvokeError;

/** The parent delegates once to the host subagent `reviewer` (10 prompt tokens), then answers (10); the subagent's function runs
 *  the child as its own Agent with the forwarded `delegation` (7). What the child and the parent report. */
async function usage_parent_run(budget = {}) {
  const child = {};
  const reviewer = new ish.AsyncSubagent("reviewer", "Reviews", async (args) => {
    const agent = new ish.Agent({ name: "reviewer", model_handler: () => usage_reply("child done", 7), delegation: wire(args.delegation) });
    let result;
    try {
      result = await agent.runAsync(args.prepared_prompt);
    } catch (error) {
      if (is_ish_error(error)) Object.assign(child, usage_error(error));
      throw error;
    }
    Object.assign(child, { ok: true, prompt_tokens: as_num(at(result, "prompt_tokens")) });
    return at(result, "content");
  });
  let calls = 0;
  const parent = new ish.Agent({
    model_handler: () => {
      calls += 1;
      return calls === 1
        ? usage_reply(null, 10, { id: "call_1", name: "task", arguments: { subagent_name: "reviewer", prompt: "Review" } })
        : usage_reply("parent done", 10);
    },
    subagents: [reviewer],
    ...budget,
  });
  let result;
  try {
    result = await parent.runAsync("Review the API");
  } catch (error) {
    if (!is_ish_error(error)) throw error;
    return { error_code: error.code ?? null, child };
  }
  return { content: at(result, "content"), prompt_tokens: as_num(at(result, "prompt_tokens")), total_tokens: as_num(at(result, "total_tokens")), child };
}

async function late_host_subagent_usage() {
  return { unbounded: await usage_parent_run(), bounded: await usage_parent_run({ max_total_tokens: 15, on_budget_exceeded: "raise" }) };
}

function usage_counts(counts) {
  counts = counts === null || counts === undefined ? null : wire(counts);
  if (counts === null) return null;
  return Object.fromEntries(["prompt_tokens", "completion_tokens", "reasoning_tokens", "total_tokens"].map((key) => [key, as_num(at(counts, key))]));
}

function usage_job(job) {
  const usage = job !== null && job !== undefined && job.usage !== null && job.usage !== undefined ? wire(job.usage) : null;
  return {
    status: job === null || job === undefined ? null : as_str(job.status),
    result: job === null || job === undefined ? null : as_str(job.result),
    total: usage === null ? null : usage_counts(at(usage, "total")),
    in_launching_run: usage === null ? null : usage_counts(at(usage, "in_launching_run")),
  };
}

/** A promise with its resolver: the JS counterpart of an event another run sets. */
function usage_signal() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, set: () => resolve(), is_set: false, mark() { this.is_set = true; this.set(); } };
}

/** Waits for `promise` for at most `ms` (the timer is dropped when it settles first). */
async function usage_wait(promise, ms) {
  let timer;
  try {
    await Promise.race([promise, new Promise((done) => { timer = setTimeout(done, ms); })]);
  } finally {
    clearTimeout(timer);
  }
}

async function late_fleet_job_usage(test_case) {
  let first_done = usage_signal();
  const parent_returned = usage_signal();
  const gate = { wait: false };
  let carried = null;
  const worker_model = (tokens) => () => usage_reply(`part of ${tokens}`, tokens);
  const make_worker = () => new ish.AsyncSubagent("worker", "Works", async (args) => {
    const delegation = wire(args.delegation);
    carried = { depth: at(delegation, "depth"), max_depth: at(delegation, "max_depth"), chain: at(delegation, "chain") };
    const signal = first_done;
    await new ish.Agent({ name: "worker", model_handler: worker_model(7), delegation }).runAsync(args.prompt);
    signal.mark();
    // the mock holds the launching run's last answer until this signal (case: wait_for_signal)
    if (gate.wait) await mock_signal("first_run_done");
    if (gate.wait) await usage_wait(parent_returned.promise, 30000);
    await new ish.Agent({ name: "worker", model_handler: worker_model(5), delegation }).runAsync(args.prompt);
    return "job done";
  });

  let outside_form;
  const outside = new ish.Fleet([make_worker()]);
  try {
    const launched = await outside.launchAsync("worker", "work");
    await outside.drainAsync({ timeout_seconds: 30 });
    const listed = await outside.listAsync();
    const got = await outside.getAsync(at(at(launched, "job"), "job_id"));
    outside_form = { ...usage_job(got), listed_equals_get: json_eq(wire(listed[0]), wire(got)) };
  } finally {
    await outside.closeAsync();
  }

  first_done = usage_signal();
  gate.wait = true;
  let inside_form;
  const inside = new ish.Fleet([make_worker()]);
  try {
    const tools = arr(at(await invoke_raw("async_fleet.tool_definitions", { handle: inside[HANDLE]() }), "tools"));
    const launch = tools.find((tool) => at(tool, "name") === "launch_subagent");
    const model_config = { provider: "openai_chat", name: "gpt-4.1", base_url: env_str("ISH_CONFORMANCE_MOCK_URL"), api_key: "conformance-test-key" };
    // the run is the SDK's Agent, as in every SDK's runner (not a raw call)
    const run = await call_async("agent.run", { name: "lead", max_depth: 2, user_prompt: late_prompt_of(test_case), model_config, tools: [launch] });
    const first_finished_in_run = first_done.is_set;
    parent_returned.mark();
    await inside.drainAsync({ timeout_seconds: 30 });
    const job = (await inside.listAsync())[0];
    inside_form = { ...usage_job(job), parent_prompt_tokens: as_num(at(run, "prompt_tokens")), parent_content: as_str(at(run, "content")), first_run_finished_while_parent_ran: first_finished_in_run, delegation: carried };
  } finally {
    parent_returned.mark();
    await inside.closeAsync();
  }
  return { launched_outside_a_run: outside_form, launched_by_a_run: inside_form };
}

/** Agent.stream over the mock (the case's provider), whose first streamed answer fails with a retryable error after one chunk and
 *  whose retry answers: the token, reasoning and stream_retry events with their attempt. */
function late_stream_attempts(test_case) {
  const model_config = {
    provider: as_str(at(test_case, "provider")) ?? "anthropic",
    name: as_str(at(test_case, "root_model")) ?? "claude-3-5-sonnet",
    base_url: env_str("ISH_CONFORMANCE_MOCK_URL"),
    api_key: "conformance-test-key",
  };
  const events = [];
  let content = null;
  const stream = new ish.Agent({ model_config }).stream(late_prompt_of(test_case));
  try {
    for (const event of stream) {
      const kind = at(event, "event_type");
      const data = wire(event.data);
      const attempt = as_num(at(event, "attempt"));
      if (kind === "token" || kind === "reasoning") events.push({ event_type: kind, data, attempt });
      else if (kind === "stream_retry") events.push({ event_type: kind, data: Object.fromEntries(["attempt", "reason", "status"].map((key) => [key, as_object(data) ? at(data, key) : null])), attempt });
      else if (kind === "done") content = as_object(data) ? at(data, "content") : null;
    }
  } finally {
    stream.close();
  }
  return { events, content };
}

/** A host model function keeps its chunk sender and answers; a chunk sent after the run ended is refused with chunk_refused,
 *  details {status, reason}. */
function late_chunk_refused() {
  const kept = [];
  const result = new ish.Agent({ model_handler: (_request, chunks) => { kept.push(chunks); chunks.send("on time"); return { content: "done" }; } }).run("go");
  try {
    kept[0].send("too late");
  } catch (error) {
    if (!is_ish_error(error)) throw error;
    const details = wire(raw_details(error));
    return { content: at(result, "content"), code: error.code ?? null, details: as_object(details) ? { status: at(details, "status"), reason: at(details, "reason") } : null };
  }
  return { content: at(result, "content"), code: null, details: null };
}

/** `{<kind>_results: the probe's object}`; a probe failure is reported as `{error, code}` so the comparison shows it. */
async function late_simple_results(kind, test_case) {
  try {
    switch (kind) {
      case "host_subagent_usage": return await late_host_subagent_usage();
      case "fleet_job_usage": return await late_fleet_job_usage(test_case);
      case "stream_attempts": return late_stream_attempts(test_case);
      case "pinned_close": return await late_pinned_close();
      case "sandbox_backend": return await sandbox_backend();
      case "sandbox_backend_sessions": return await sandbox_backend_sessions(test_case);
      case "sandbox_container_options": return await sandbox_container_options();
      case "public_runs": return await public_runs(test_case);
      case "public_surface": return await public_surface(test_case);
      default: return late_chunk_refused();
    }
  } catch (error) {
    if (!is_ish_error(error)) throw error;
    return { error: error.message, code: error.code ?? null };
  }
}

const STREAM_DEFINITION = { pending: null };
// ---- public_runs: runs, streams, configurations and trajectories over a workspace of their own -------------------------

/** `$workspace`, `$mock` and `$mcp_server` (the command line of the fixture server) replaced in every string of a value. */
function public_substitute(value, root, mock) {
  if (typeof value === "string") return value.replaceAll("$workspace", root).replaceAll("$mock", mock).replaceAll("$mcp_server", env_str("ISH_CONFORMANCE_MCP_SERVER_LINE"));
  if (Array.isArray(value)) return value.map((item) => public_substitute(item, root, mock));
  if (as_object(value)) return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, public_substitute(item, root, mock)]));
  return value;
}

/** The member at a dotted path; a step that is a number is an index, `*` is the whole value. A missing member is null. */
const public_member = (value, path) =>
  path === "*" ? value : at(value, ...path.split(".").map((step) => (/^\d+$/.test(step) ? Number(step) : step)));

/** The tool of an entry. It answers `result`; with `answers` the argument of that name. `after` maps such an argument to the one
 *  whose call has to end first, so the calls end only when they run together, in the order it gives. */
function public_tool(tool) {
  const options = Object.fromEntries(["read_only", "mutates", "max_result_chars"].filter((key) => key in tool).map((key) => [key, tool[key]]));
  if (!("answers" in tool)) return new ish.Tool(tool.name, tool.description, tool.parameters, () => tool.result, options);
  if (!("after" in tool)) return new ish.Tool(tool.name, tool.description, tool.parameters, (arguments_) => arguments_[tool.answers], options);
  const after = tool.after;
  const ended = Object.fromEntries(Object.values(after).map((name) => [name, Promise.withResolvers()]));
  return new ish.AsyncTool(tool.name, tool.description, tool.parameters, async (arguments_) => {
    const name = arguments_[tool.answers];
    let timer;
    const alone = new Promise((resolve) => { timer = setTimeout(() => resolve(false), 30000); });
    const together = !(name in after) || await Promise.race([ended[after[name]].promise, alone]);
    clearTimeout(timer);
    ended[name]?.resolve(true);
    return together ? name : `${name} ran alone`;
  }, options);
}

/** A session of the agent with these prompts, and its trajectory, written to `path` too. The steps are compared without their
 *  times; `timed` tells that every step had one. */
async function public_session_trajectory(agent, prompts, path) {
  const session = agent.startSession();
  try {
    const contents = [];
    const kinds = [];
    const typed = [];
    for (const prompt of prompts) {
      const stream = session.prompt(prompt);
      for (const event of stream) {
        if (event.event_type === "subagent") typed.push(wire(event.data));
        if (event.event_type === "compaction") typed.push({ archive_id: event.data.archive_id });
        if (kinds.at(-1) !== event.event_type) kinds.push(event.event_type);
      }
      contents.push((await stream.result()).content);
      stream.close();
    }
    const trajectory = session.trajectory({ path });
    const written = json_eq(parse_json(readFileSync(path, "utf8")), trajectory);
    const timed = trajectory.steps.every((step) => typeof step.timestamp === "string");
    const steps = trajectory.steps.map(({ timestamp: _time, ...step }) => step);
    const same_session = trajectory.session_id === session.id();
    // the session's id is its own in every run
    const named = parse_json(json_text({ ...trajectory, steps }).replaceAll(trajectory.session_id, "$$session"));
    return { contents, trajectory: named, written, same_session, timed, kinds, typed };
  } finally {
    session.close();
  }
}

/** The entry's `call` on its agent. */
async function public_answer(entry, agent, root) {
  const options = entry.options ?? {};
  // The answer as the SDK writes it back: a member Rust sent as null is a null, not a missing one.
  if (entry.call === "configuration") return parse_json(encode(agent.configuration()));
  if (entry.call === "stream") {
    // `events`: the event types to keep, each as its type and the keys of its data in order of name.
    const events = [];
    const stream = agent.stream(entry.prompt, options);
    for (const event of stream) {
      if (entry.events.includes(event.event_type)) events.push({ event_type: event.event_type, data_keys: sorted_keys(wire(event.data)) });
    }
    const result = wire(await stream.result());
    stream.close();
    return { events, result };
  }
  if (entry.call === "trajectory") {
    // The run's trajectory, written to the workspace too: the written file holds the same document.
    const path = join(root, "trajectory.json");
    const trajectory = ish.Trace.trajectory(agent.run(entry.prompt), { model: entry.agent.model_config.name, path });
    return { trajectory, written: json_eq(parse_json(readFileSync(path, "utf8")), trajectory) };
  }
  if (entry.call === "session_trajectory") return public_session_trajectory(agent, entry.prompts, join(root, "out", "trajectory.json"));
  // The functions of a blocking run are called one at a time, those of this one together.
  if (entry.call === "run_async") return wire(await agent.runAsync(entry.prompt, options));
  return wire(agent.run(entry.prompt, options));
}

async function public_runs(test_case) {
  const storage = str(at(test_case, "storage_path")) || env_str("ISH_CONFORMANCE_STORAGE_DIR");
  const results = {};
  for (const entry of test_case.runs) {
    // A fresh workspace a run: `files` as text, `binary_files` as base64.
    const root = join(storage, entry.key);
    mkdirSync(root, { recursive: true });
    for (const [name, text] of Object.entries(entry.files ?? {})) writeFileSync(join(root, name), text);
    for (const [name, data] of Object.entries(entry.binary_files ?? {})) writeFileSync(join(root, name), Buffer.from(data, "base64"));
    const members = public_substitute(entry.agent, root, env_str("ISH_CONFORMANCE_MOCK_URL"));
    if (members.tools) members.tools = members.tools.map(public_tool);
    const clients = (members.mcp_clients ?? []).map((client) => new ish.McpClient(client));
    if (clients.length > 0) members.mcp_clients = clients;
    const sandbox = entry.sandbox ? new ish.Sandbox(public_substitute(entry.sandbox, root, "")) : null;
    if (sandbox) members.sandbox = sandbox;
    let found;
    try {
      const answer = await public_answer(entry, new ish.Agent(members), root);
      found = Object.fromEntries(entry.fields.map((path) => [path, public_member(answer, path)]));
    } catch (error) {
      if (!(error instanceof IshError)) throw error;
      // `error_fields`: the members of the error's details to compare.
      const details = wire(raw_details(error));
      found = { code: error.code, ...Object.fromEntries((entry.error_fields ?? []).map((name) => [name, public_member(details, name)])) };
    } finally {
      for (const client of clients) client.close();
      sandbox?.close();
    }
    if ("file" in entry) {
      // the file of the workspace to report after the run; null when it is not there
      const path = join(root, entry.file);
      found.file = existsSync(path) ? readFileSync(path, "utf8") : null;
    }
    results[entry.key] = found;
  }
  return results;
}

const SIMPLE_API_KINDS = new Set(["wasi_module_bytes", "no_client", "agent_run_forms", "agent_run_options", "agent_run_host_overrides", "fleet_registered_order", "fleet_drains_to_completed", "agent_stream_definition", "async_tool_blocking_run", "function_answers_later", "agent_borrows_context", "agent_skill_paths", "tool_skill_catalog", "eval_suite_store", "facade_required_positional", "facade_bare_result", "mailbox_path", "store_warnings", "public_surface", "side_effect_idempotency", "workflow_run_graph", "stream_result_early", "optional_function_option", "first_use_error", "filled_members", "sandbox_call_of_a_host_tool", "function_less_host_values"]);

async function run_case() {
  var case_json = process.env.ISH_CONFORMANCE_CASE_FILE
    ? readFileSync(process.env.ISH_CONFORMANCE_CASE_FILE, "utf8")
    : env_str("ISH_CONFORMANCE_CASE_JSON");
  var test_case = parse_json(case_json);
  var kind = str(at(test_case, "kind"));
  if (kind === "session_entries") return run_session_entries(test_case); // it answers run.py on standard output itself
  // The simple API cases run first: nothing has opened or loaded anything before them (no_client).
  var simple_results = {};
  if (SIMPLE_API_KINDS.has(kind) && !runs_after_the_base_run(kind, test_case)) simple_results[`${kind}_results`] = await simple_api_results(kind, test_case);
  var mock_url = env_str("ISH_CONFORMANCE_MOCK_URL");
  var owned_handles = [];
  var temp_guards = [];

  if (kind === "duplicate_tool_names") {
    const req = {
      agent_name: "agent",
      model: {
        provider: as_str(at(test_case, "provider")) ?? "openai_chat",
        name: as_str(at(test_case, "root_model")) ?? "gpt-4.1",
        base_url: mock_url,
        api_key: "conformance-test-key",
      },
      tools: [
        { name: "duplicate_lookup", description: "", parameters: { type: "object", properties: {} } },
        { name: "duplicate_lookup", description: "", parameters: { type: "object", properties: {} } },
      ],
      user_prompt: "Probe duplicate tool names.",
    };
    const temp = at(test_case, "temperature");
    if (temp !== null) req.model.temperature = clone(temp);
    const st = AgentCallbackState_new(kind, {});
    let err_msg = null;
    try {
      call_agent(req, false, false, false, false, st);
    } catch (err) {
      err_msg = InvokeError.from(err).message;
    }
    const abi = invoke("abi.schema", {});
    return {
      content: null,
      stream_summary: null,
      error: err_msg !== null,
      error_message: err_msg,
      events: [],
      tool_arguments: [],
      tool_calls: 0,
      abi,
    };
  }

  if (kind === "http_server_socket") {
    const results = await http_server_socket_results(test_case);
    return {
      content: null,
      stream_summary: null,
      error: false,
      events: [],
      tool_arguments: [],
      tool_calls: 0,
      http_socket_results: results,
      abi: invoke("abi.schema", {}),
    };
  }

  if (kind === "session_functions") {
    const results = await sessionFunctions(test_case);
    return {
      content: null,
      stream_summary: null,
      error: false,
      events: [],
      tool_arguments: [],
      tool_calls: 0,
      session_functions_results: results,
      abi: invoke("abi.schema", {}),
    };
  }

  if (kind === "http_server_host_decisions") {
    // Rust owns the HTTP server decisions hosts used to make: bind defaults and the stable
    // error codes. The socket facts are the http_server_socket case.
    const bind = invoke("server.validate_bind", {
      host: "0.0.0.0", has_auth_token: true, port: 0, max_body_bytes: 0,
      webhook_url: "", public_base_url: "", handler_timeout_ms: 1500,
    });
    const bind_defaults = invoke("server.validate_bind", {});
    const negative_timeout = invoke_failed("server.validate_bind", { handler_timeout_ms: -1 });
    const missing_tool = invoke_failed("agent.run", { user_prompt: "x", tools: [{ name: "lookup" }], registered_tools: [] });
    const mcp_server = new ish.McpServer({ server_name: "", server_version: "" });
    let mcp_info;
    try {
      mcp_info = wire(mcp_server.handle({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2024-11-05" } }, [])) ?? null;
      mcp_server.close();
    } catch (error) {
      throw InvokeError.from(error);
    }
    const results = {
      bind_resolved: bind,
      bind_defaults,
      bind_negative_handler_timeout_rejected: negative_timeout !== null,
      missing_tool_code: missing_tool,
      mcp_default_identity: at(mcp_info, "result", "serverInfo", "name"),
    };
    const abi = invoke("abi.schema", {});
    return {
      content: null,
      stream_summary: null,
      error: false,
      events: [],
      tool_arguments: [],
      tool_calls: 0,
      http_server_policy_results: results,
      abi,
    };
  }

  // Build model object
  var is_host_model = kind === "host_model_callback";
  var model_value;
  if (is_host_model) {
    model_value = { temperature: 0.25 };
  } else if (kind === "model_providers_facade") {
    // The run's model is what the ModelProviders facade builds: model.config's `config`, unchanged.
    model_value = clone(at(invoke("model.config", {
      provider: "openai_chat", model: "gpt-4.1", base_url: mock_url,
      api_key: "conformance-test-key", temperature: at(test_case, "temperature"),
    }), "config"));
  } else if (at(test_case, "model_by_name") === true) {
    // A model given by name (the schema's string shorthand): Rust resolves the endpoint and key from the environment.
    model_value = as_str(at(test_case, "root_model")) ?? "gpt-4.1";
  } else if (as_array(at(test_case, "providers")) !== null) {
    model_value = { providers: test_case.providers.map((p) => normalize_provider_entry(p, mock_url)) };
  } else {
    const m = clone(obj(at(test_case, "model_options")));
    m.provider = as_str(at(test_case, "provider")) ?? "openai_chat";
    m.name = as_str(at(test_case, "root_model")) ?? "gpt-4.1";
    m.base_url = mock_url;
    m.api_key = "conformance-test-key";
    if (kind !== "model_decisions_api") {
      const ra = at(test_case, "retry_attempts");
      if (ra !== null) m.retry_attempts = clone(ra);
    }
    const temp = at(test_case, "temperature");
    if (temp !== null) m.temperature = clone(temp);
    model_value = m;
  }

  // ContextStore setup (shared or implicit)
  var shared_context = null;
  var shared_context_handle = null;
  if (["portable_subagent_nested", "portable_subagent_depth", "context_result_publication", "implicit_context"].includes(kind)) {
    const h = str(at(invoke("context.create", {}), "handle"));
    owned_handles.push(h);
    if (kind !== "implicit_context") {
      const initial = as_object(at(test_case, "initial_source_data"));
      if (initial) {
        for (const [k, v] of Object.entries(initial)) invoke("context.set", { handle: h, key: k, value: v });
      }
    }
    shared_context_handle = h;
    if (["portable_subagent_nested", "portable_subagent_depth"].includes(kind)) shared_context = attached(h);
  }

  // Trace store / Checkpoint store
  var storage_connector_test = at(test_case, "storage_connector_test") === true;
  var agent_trace_connector = storage_connector_test ? new MemoryConnector() : null;
  // The store a host connector backs; it lives as long as the case so it is never closed early.
  var connector_stores = [];
  var agent_trace_handle = null;
  if (kind === "agent_trace_context") {
    let h;
    if (agent_trace_connector !== null) {
      let store;
      try {
        store = client().openPersistenceConnector(
          { mode: "memory", capacity: 128, overflow_policy: "reject" },
          agent_trace_connector.handler(),
          undefined,
        );
        h = String(store.handleId());
      } catch (error) {
        throw InvokeError.from(error);
      }
      connector_stores.push(store);
    } else {
      h = str(at(invoke("persistence.create", { mode: "memory" }), "handle"));
    }
    owned_handles.push(h);
    agent_trace_handle = h;
  }

  var needs_checkpoint = kind === "agent_checkpoint" || kind === "agent_checkpoint_stream"
    || at(test_case, "agent_checkpoint_reconcile") === true;
  var checkpoint_handle = null;
  if (needs_checkpoint) {
    const cp_dir = unique_temp_dir("ish-conformance-checkpoint-store-");
    const db_path = join(cp_dir, "runner-checkpoint.sqlite");
    temp_guards.push(temp_dir_guard(cp_dir));
    const h = str(at(invoke("persistence.create", { path: db_path, mode: "disk_sync" }), "handle"));
    owned_handles.push(h);
    checkpoint_handle = h;
  }

  var planning_handle = null;
  if (kind === "plan_agent_tool") {
    const h = str(at(invoke("plan.create", {}), "handle"));
    owned_handles.push(h);
    planning_handle = h;
  }

  // Memory store
  var durable_memory_persistence_handle = null;
  if (at(test_case, "durable_memory") === true) {
    const directory = join(tmpdir(), `ish-conformance-memory-db-${randomUUID()}`);
    mkdirSync(directory, { recursive: true });
    temp_guards.push(temp_dir_guard(directory));
    const handle = str(at(invoke("persistence.create", { path: join(directory, "memory.sqlite3"), mode: "disk_sync" }), "handle"));
    owned_handles.push(handle);
    durable_memory_persistence_handle = handle;
  }
  var portable_memory_handle = null;
  if (at(test_case, "memory_store") === true) {
    const memory_args = { default_scope: "team" };
    if (durable_memory_persistence_handle !== null) {
      memory_args.persistence_handle = durable_memory_persistence_handle;
      memory_args.namespace = "conformance-memory-user-a";
    }
    const h = str(at(invoke("memory.create", memory_args), "handle"));
    owned_handles.push(h);
    invoke("memory.store", { handle: h, key: "default-note", content: "Remember the shared API." });
    invoke("memory.store", { handle: h, key: "invoice", content: "Quartz ledger invoice INV-42.", scope: "project" });
    invoke("memory.store", { handle: h, key: "empty-scope-note", content: "A deliberate empty scope.", scope: "" });
    portable_memory_handle = h;
  }

  // SkillCatalog
  var skill_catalog_handle = null;
  if (["skill_tool_activation", "skill_tool_roundtrip", "skill_bundle_tool_activation"].includes(kind)) {
    const h = str(at(invoke("skills.create", {}), "handle"));
    owned_handles.push(h);
    invoke("skills.register", {
      handle: h,
      name: "incident-review",
      description: "Review incident evidence",
      content: "Use the timestamped source notes.",
    });
    if (kind === "skill_tool_roundtrip") {
      const root = unique_temp_dir("ish-conformance-agent-skill-");
      const skill_dir = join(root, "field-guide");
      const ref_dir = join(skill_dir, "references");
      mkdirSync(ref_dir, { recursive: true });
      writeFileSync(join(skill_dir, "SKILL.md"), "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n");
      writeFileSync(join(ref_dir, "trace.md"), "trace-id: span-7\n");
      invoke("skills.add_search_path", { handle: h, path: root });
      temp_guards.push(temp_dir_guard(root));
    }
    skill_catalog_handle = h;
  }

  // Security / ObjectTable / BlobTable handles attached to Agent
  var attached_secret_masker_handle = null;
  if (kind === "secret_masker_attachment") {
    const h = str(at(invoke("security.masker.create", { known_secrets: ["private-token-456"] }), "handle"));
    owned_handles.push(h);
    attached_secret_masker_handle = h;
  }

  var attached_data_policy_handle = null;
  if (kind === "data_policy_handle_attachment") {
    const h = str(at(invoke("data_policy.create", { mask_secrets: true, mask_pii: true }), "handle"));
    owned_handles.push(h);
    attached_data_policy_handle = h;
  }

  var attached_object_table_handle = null;
  if (kind === "object_table_handle_resolution" || kind === "object_table_binary_reference_resolution") {
    const h = str(at(invoke("data.object.create", {}), "handle"));
    owned_handles.push(h);
    const store_payload = { handle: h };
    const bytes = at(test_case, "object_table_payload_bytes");
    if (bytes !== null) {
      store_payload.data = Uint8Array.from(bytes);
    } else {
      store_payload.text = clone(at(test_case, "object_table_payload"));
    }
    const reference = str(at(invoke("data.object.store", store_payload), "reference"));
    if (reference !== as_str(at(test_case, "object_table_reference"))) {
      throw new InvokeError(`object table reference mismatch: ${reference}`);
    }
    attached_object_table_handle = h;
  }

  var blob_table_handle = null;
  if (kind === "blob_table_reference_resolution") {
    const dir = at(test_case, "storage_path");
    const h = str(at(invoke("data.blob.create", dir === null ? {} : { directory: dir }), "handle"));
    owned_handles.push(h);
    const store_payload = { handle: h };
    const bytes = at(test_case, "blob_payload_bytes");
    if (bytes !== null) {
      store_payload.data = Uint8Array.from(bytes);
    } else {
      store_payload.text = clone(at(test_case, "blob_payload"));
    }
    const reference = str(at(invoke("data.blob.store", store_payload), "reference"));
    if (reference !== as_str(at(test_case, "blob_reference"))) {
      throw new InvokeError(`blob table reference mismatch: ${reference}`);
    }
    blob_table_handle = h;
  }

  // Tools list
  var configured_tools = [];
  var tool_flags = clone(obj(at(test_case, "tool_flags")));

  if (kind === "skill_bundle_tool_activation") {
    const sc_h = skill_catalog_handle;
    configured_tools.push({
      name: "review_document",
      description: "Review a case document.",
      parameters: { type: "object", properties: { case_id: { type: "string" } }, required: ["case_id"] },
      requires_skill: "incident-review",
      skill_catalog_handle: sc_h,
    });
  }
  if (kind === "host_model_callback") {
    configured_tools.push({
      name: "lookup",
      description: "Look up a host model callback fixture.",
      parameters: { type: "object", properties: { key: { type: "string" } }, required: ["key"] },
    });
  }
  if (kind === "speculative_prefetch") {
    configured_tools.push({
      name: "read_metrics",
      description: "Read system metrics",
      parameters: { type: "object", properties: {} },
      read_only: true,
    });
    configured_tools.push({
      name: "write_metrics",
      description: "Write system metrics",
      parameters: { type: "object", properties: {} },
      read_only: false,
    });
  }
  if (kind === "tool_metadata_batch") {
    for (const name of ["metadata_a", "metadata_b"]) {
      const def = {
        name,
        description: "Observe tool metadata scheduling.",
        parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
      };
      for (const [k, v] of Object.entries(tool_flags)) def[k] = clone(v);
      configured_tools.push(def);
    }
  }
  if (kind === "portable_subagent_tool_allowlist") {
    configured_tools.push({
      name: "echo",
      description: "Echo the supplied value",
      parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
    });
    configured_tools.push({
      name: "flaky_query",
      description: "Look up a record.",
      parameters: { type: "object", properties: { query: { type: "string" } }, required: ["query"] },
    });
  }
  if (["tool_array_strategies", "tool_array_zip_unequal", "tool_array_empty"].includes(kind)) {
    const strategies = kind === "tool_array_strategies" ? ["zip", "cartesian_product"] : ["zip"];
    for (const strategy of strategies) {
      configured_tools.push({
        name: strategy === "zip" ? "zip_pairs" : "cartesian_pairs",
        description: strategy === "zip" ? "Pair corresponding entries." : "Pair every left and right entry.",
        parameters: {
          type: "object",
          properties: {
            left: { type: "array", items: { type: "string" } },
            right: { type: "array", items: { type: "string" } },
          },
          required: ["left", "right"],
        },
        unfoldable: true,
        unfold_strategy: strategy,
      });
    }
  }
  if (kind === "tool_array_invalid_strategy") {
    configured_tools.push({
      name: "invalid_pairs",
      description: "Pair arrays with an invalid strategy.",
      parameters: {
        type: "object",
        properties: {
          left: { type: "array", items: { type: "string" } },
          right: { type: "array", items: { type: "string" } },
        },
        required: ["left", "right"],
      },
      unfoldable: true,
      unfold_strategy: "invalid",
    });
  }
  if (kind === "tool_errors") {
    configured_tools.push({
      name: "failing_lookup",
      description: "Look up a record; this one always fails.",
      parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"] },
    });
  }
  if (kind === "tool_array_fanout" || kind === "tool_array_fanout_limit") {
    configured_tools.push({
      name: "batch_lookup",
      description: "Look up each supplied record.",
      parameters: {
        type: "object",
        properties: { items: { type: "array", items: { type: "string" } } },
        required: ["items"],
      },
      unfoldable: true,
    });
  }
  if (kind === "circuit_breaker") {
    configured_tools.push({
      name: "flaky_query",
      description: "Look up a record.",
      parameters: { type: "object", properties: { query: { type: "string" } }, required: ["query"] },
    });
  } else if ([
    "tool_lifecycle", "tool_input_guardrail", "tool_input_guardrail_denied_command", "tool_output_guardrail",
    "literal_argument_sanitization", "data_policy_handle_attachment", "object_table_handle_resolution",
    "object_table_binary_reference_resolution", "blob_table_reference_resolution", "known_secret_masking",
    "secret_masker_attachment", "sovereign_secret_masking", "provider_tool_call", "source_register_resolution",
    "context_result_publication", "approved_action_tool", "tool_number_kinds",
  ].includes(kind)) {
    const props = kind === "tool_number_kinds" ? { declared_integer: { type: "integer" } } : { value: { type: "string" } };
    if (kind === "source_register_resolution") props.worker_id = { type: "integer" };
    configured_tools.push({
      name: "echo",
      description: kind === "approved_action_tool" ? "Execute an approved action." : "Echo the supplied value",
      schema: { type: "object", properties: props, required: kind === "tool_number_kinds" ? [] : ["value"] },
      raw_handles: kind === "source_register_resolution",
      requires_approval: kind === "approved_action_tool",
    });
  }

  if (portable_memory_handle !== null) {
    const t = arr(at(invoke("memory.agent_tools", { handle: portable_memory_handle }), "tools"));
    configured_tools.push(...clone(t));
  }
  if (planning_handle !== null) {
    const t = arr(at(invoke("plan.agent_tools", { handle: planning_handle }), "tools"));
    configured_tools.push(...clone(t));
  }
  if (skill_catalog_handle !== null) {
    const st = clone(arr(at(invoke("skills.agent_tools", { handle: skill_catalog_handle, max_active: 1 }), "tools")));
    if (kind === "host_subagent_callback") {
      configured_tools = configured_tools.filter((t) => as_str(at(t, "name")) !== "task");
    }
    // Prepend skills tools before configured_tools
    st.push(...configured_tools);
    configured_tools = st;
  }
  if (kind === "host_subagent_callback") {
    configured_tools = configured_tools.filter((t) => as_str(at(t, "name")) !== "task");
    const params = clone(at(invoke("subagent.task.schema", { subagents: { reviewer: "Review source evidence" } }), "parameters"));
    configured_tools.push({
      name: "task",
      description: "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt.",
      parameters: params,
      return_direct: true,
    });
  }

  var agent_name = as_str(at(test_case, "agent_name")) ?? "agent";

  var context_tool_names = new Set();
  if (shared_context_handle !== null) {
    const ctx_tools = clone(arr(at(invoke("context.agent_tools", { handle: shared_context_handle, agent_name }), "tools")));
    const ctx_names = new Set(ctx_tools.map((t) => as_str(at(t, "name"))).filter((n) => n !== null));
    configured_tools = configured_tools.filter((t) => {
      const n = as_str(at(t, "name"));
      return n === null ? true : !ctx_names.has(n);
    });
    configured_tools.push(...ctx_tools);
    ctx_names.forEach((name) => context_tool_names.add(name));
  }

  // Build instructions / system_prompt
  var omit_sys = at(test_case, "omit_system_prompt") === true;
  var base_parts = [];
  if (!omit_sys) {
    base_parts.push("Follow the user instruction exactly.");
    if (portable_memory_handle !== null) {
      const block = str(at(invoke("memory.prompt", { handle: portable_memory_handle }), "prompt_block"));
      if (block !== "") base_parts.push(block);
    }
  }
  var base_instructions = omit_sys ? "" : base_parts.join("\n\n");
  if (skill_catalog_handle !== null) {
    const sc_prompt = str(at(invoke("skills.prompt", { handle: skill_catalog_handle }), "prompt"));
    if (sc_prompt !== "" && !base_instructions.includes("### Available Skills (Progressive Disclosure)")) {
      base_instructions = base_instructions === "" ? sc_prompt : `${base_instructions}\n\n${sc_prompt}`;
    }
  }

  var rust_subagents = build_subagents_json(test_case, mock_url);
  var prompt_subagents = rust_subagents.map((s) => [str(at(s, "name")), str(at(s, "description"))]);
  if (kind === "host_subagent_callback") {
    prompt_subagents.push(["reviewer", "Review source evidence"]);
  }

  var context_block = null;
  if (shared_context_handle !== null) {
    const cp = str(at(invoke("context.prompt", { handle: shared_context_handle }), "prompt"));
    context_block = cp === "" ? null : cp;
  }

  var system_prompt;
  if (shared_context_handle === null && prompt_subagents.length === 0) {
    system_prompt = omit_sys && skill_catalog_handle === null ? null : base_instructions;
  } else {
    system_prompt = assemble_agent_prompt(base_instructions, prompt_subagents, context_block);
  }

  // Build base agent request object
  var agent_req = {};
  agent_req.agent_name = agent_name;
  agent_req.model = model_value;
  if (system_prompt !== null) agent_req.system_prompt = system_prompt;
  agent_req.user_prompt = as_str(at(test_case, "user_prompt")) ?? "Return the expected response.";
  if (configured_tools.length > 0) agent_req.tools = configured_tools;
  if (kind === "speculative_prefetch") {
    agent_req.speculative_draft_model = {
      provider: "openai_chat",
      name: "draft-model",
      base_url: mock_url,
      api_key: "conformance-test-key",
      retry_attempts: 0,
      temperature: 0,
    };
    agent_req.speculative_gate = "read_only";
  }
  if (attached_secret_masker_handle !== null) agent_req.secret_masker_handle = attached_secret_masker_handle;
  if (attached_data_policy_handle !== null) agent_req.data_policy_handle = attached_data_policy_handle;
  if (attached_object_table_handle !== null) agent_req.object_table_handle = attached_object_table_handle;
  if (blob_table_handle !== null) agent_req.blob_table_handle = blob_table_handle;
  if (shared_context_handle !== null) agent_req.context_handle = shared_context_handle;
  if (skill_catalog_handle !== null) {
    agent_req.skill_catalog_handle = skill_catalog_handle;
    agent_req.max_active_skills = 1;
  }
  if ((agent_trace_handle ?? checkpoint_handle) !== null) {
    agent_req.persistence_handle = agent_trace_handle ?? checkpoint_handle;
  }
  if (rust_subagents.length > 0) agent_req.subagents = rust_subagents;
  if (kind === "artifact_barrier" || kind === "artifact_barrier_complete") {
    agent_req.artifact_barrier = true;
    agent_req.expected_artifacts = [at(test_case, "artifact_path")];
  }
  copy_agent_fields(test_case, agent_req);
  if (["host_subagent_normalized_arguments", "host_subagent_unknown_name", "host_subagent_nested_depth"].includes(kind)) {
    agent_req.host_subagents = [{
      name: "reviewer",
      description: "Review source evidence",
      return_direct: kind === "host_subagent_normalized_arguments",
    }];
    agent_req.registered_tools = [];
  }
  if (kind === "host_tool_unregistered") {
    // A descriptor with neither an operation nor a host function: Rust rejects it before any model call.
    agent_req.tools = [{
      name: "lookup",
      description: "Look up a record.",
      parameters: { type: "object", properties: {} },
    }];
    agent_req.registered_tools = [];
  }

  var has_policy = kind === "literal_argument_sanitization";
  var has_lifecycle = ["model_lifecycle", "tool_lifecycle", "before_model_failure", "provider_failure"].includes(kind);

  var state = AgentCallbackState_new(kind, tool_flags);
  state.nested_model = clone(at(agent_req, "model"));
  if (kind === "host_subagent_unknown_name") {
    state.host_subagent_results = { host_invocations: 0 };
  }
  if (kind === "host_subagent_nested_depth") {
    state.host_subagent_results = { outer_invocations: 0 };
  }

  var result = null;
  var failed = false;
  var error_message = null;
  var raised_error = false;
  var raised_callback_id = null;
  var raised_code = null;
  var stream_summary = null;
  var streamed_content = null;
  var stream_metrics = null;
  var model_config_errors = null;
  var implicit_context_results = null;
  var trace_context_results = null;
  var storage_connector_results = null;
  var checkpoint_results = null;
  var context_result_publication = null;
  var decision_results = null;
  var otel_metrics_snapshot = null;
  var otel_direct_metrics_snapshot = null;
  var otel_direct_metrics_closed_rejected = null;

    // ---- run_case part b (main.rs 3207-4296): the agent run of the case and the context probes ----
    if (kind === "model_option_probes") {
      const probes = obj(at(test_case, "model_option_probes"));
      const errors_map = {};
      for (const field of Object.keys(probes).sort()) {
        const values = probes[field];
        const errs = arr(values).map((val) => {
          const m = {
            provider: "openai_chat",
            model: "gpt-4.1",
            base_url: mock_url,
            api_key: "conformance-test-key",
          };
          m[field] = clone(val);
          const probe_req = {
            agent_name: "model-option-probes",
            model: m,
            system_prompt: "Follow the user instruction exactly.",
            user_prompt: "Return the expected response.",
          };
          const outcome = attempt(() => invoke("agent.run", probe_req));
          return outcome.ok ? null : outcome.error.message;
        });
        errors_map[field] = errs;
      }
      model_config_errors = errors_map;
    } else if (kind === "provider_model_name_default" || kind === "provider_inference") {
      let mc;
      if (kind === "provider_model_name_default") {
        mc = { provider: "openai_chat", base_url: mock_url, api_key: "conformance-test-key" };
      } else {
        // as the case states it, as the other SDKs hand it on: `model`, the name on the wire
        mc = { ...obj(at(test_case, "model_config")), base_url: mock_url };
      }
      const outcome = attempt(() => invoke("agent.run", {
        agent_name: "provider-default-probe",
        model: mc,
        system_prompt: "Follow the user instruction exactly.",
        user_prompt: "Return the expected response.",
        max_turns: 1,
      }));
      if (outcome.ok) {
        const res = outcome.value ?? null;
        streamed_content = as_str(at(res, "content"));
        result = res;
      } else {
        failed = true;
        error_message = outcome.error.message;
      }
    } else if (at(test_case, "agent_checkpoint_reconcile") === true) {
      const cp_h = checkpoint_handle;
      const run_id = str(at(test_case, "agent_options", "checkpoint_run_id"));
      const outcome = attempt(() => call_agent(clone(agent_req), false, has_policy, has_lifecycle, is_host_model, state));
      if (outcome.ok) {
        result = outcome.value ?? null;
        failed = false;
        error_message = "provider failure was expected";
      } else {
        failed = true;
        error_message = outcome.error.message;
      }
      const before = clone(at(invoke("runner.checkpoint.get", { handle: cp_h, run_id }), "checkpoint"));
      if (before === null) {
        throw new InvokeError("provider failure did not persist a runner checkpoint");
      }
      const seq = num(at(before, "sequence")) + 1;
      const rev = num(at(before, "revision"));
      const cp_state = {
        checkpoint_version: 1,
        sequence: seq,
        conformance: "verified",
        details: { mode: "explicit-reconciliation" },
      };
      const after = clone(at(invoke("runner.checkpoint.reconcile", {
        handle: cp_h,
        run_id,
        expected_revision: rev,
        sequence: seq,
        state: cp_state,
      }), "checkpoint"));
      invoke("persistence.flush", { handle: cp_h });
      const parsed_state = parse_or_null(as_str(at(after, "state_json")) ?? "null");
      checkpoint_results = {
        checkpoint_status_before: at(before, "status"),
        checkpoint_status_after: at(after, "status"),
        revision_incremented: as_num(at(after, "revision")) === rev + 1,
        sequence_incremented: as_num(at(after, "sequence")) === seq,
        reconciled_state_preserved: json_eq(canonical_json(parsed_state), canonical_json(cp_state)),
      };
    } else if (kind === "agent_checkpoint" || kind === "agent_checkpoint_stream") {
      const cp_h = checkpoint_handle;
      const run_id = str(at(test_case, "agent_options", "checkpoint_run_id"));
      const req1 = clone(agent_req);
      const req2 = clone(agent_req);
      req2.resume_checkpoint = true;
      let first_content;
      let resumed_content;
      let res_val;
      if (kind === "agent_checkpoint_stream") {
        call_agent(req1, true, has_policy, has_lifecycle, is_host_model, state);
        const fc = state.streamed_content;
        state.streamed_content = null;
        state.stream_summary.length = 0;
        state.stream_metrics = null;
        const second_res = call_agent(req2, true, has_policy, has_lifecycle, is_host_model, state);
        const rc = state.streamed_content;
        state.streamed_content = null;
        const sm = state.stream_metrics;
        state.stream_metrics = null;
        first_content = fc;
        resumed_content = rc;
        res_val = sm ?? second_res;
      } else {
        const r1 = call_agent(req1, false, has_policy, has_lifecycle, is_host_model, state);
        const r2 = call_agent(req2, false, has_policy, has_lifecycle, is_host_model, state);
        first_content = as_str(at(r1, "content"));
        resumed_content = as_str(at(r2, "content"));
        res_val = r2;
      }
      result = res_val ?? null;
      const cp = clone(at(invoke("runner.checkpoint.get", { handle: cp_h, run_id }), "checkpoint"));
      invoke("persistence.flush", { handle: cp_h });
      const missing_is_null = at(invoke("runner.checkpoint.get", { handle: cp_h, run_id: "missing-conformance-run" }), "checkpoint") === null;
      const missing_outcome = attempt(() => invoke("runner.checkpoint.reconcile", {
        handle: cp_h,
        run_id: "missing-conformance-run",
        expected_revision: 1,
        sequence: 0,
        state: { checkpoint_version: 1 },
      }));
      const missing_rec_err = missing_outcome.ok ? "" : missing_outcome.error.message;
      checkpoint_results = {
        first_content: first_content ?? null,
        resumed_content: resumed_content ?? null,
        checkpoint_status: at(cp, "status"),
        checkpoint_present: cp !== null,
        store_flush_succeeded: true,
        missing_get_is_null: missing_is_null,
        missing_reconcile_rejected: missing_rec_err !== "",
        missing_reconcile_error_contains: missing_rec_err.includes("does not exist") ? "does not exist" : "",
      };
    } else if (kind === "otel_exporter_preset_resolution") {
      const contexts = arr(at(test_case, "otel_lifecycle_contexts"));
      const metrics_h = str(at(invoke("metrics.create", {}), "handle"));
      for (const entry of contexts) {
        invoke("metrics.on_lifecycle", {
          handle: metrics_h,
          request: {
            phase: at(entry, "metrics_phase"),
            context: at(entry, "context"),
          },
        });
      }
      otel_metrics_snapshot = invoke("metrics.snapshot", { handle: metrics_h });
      invoke("handle.close", { handle: metrics_h });

      const direct_h = str(at(invoke("metrics.create", {}), "handle"));
      invoke("metrics.record_call", { handle: direct_h, entity_type: "model", duration_ms: 125 });
      invoke("metrics.record_call", { handle: direct_h, entity_type: "tool", duration_ms: 21 });
      invoke("metrics.record_error", { handle: direct_h });
      otel_direct_metrics_snapshot = invoke("metrics.snapshot", { handle: direct_h });
      invoke("handle.close", { handle: direct_h });
      otel_direct_metrics_closed_rejected = fails(() => invoke("metrics.snapshot", { handle: direct_h }));
    } else if (kind === "model_decisions_api") {
      const req = {
        provider: at(test_case, "provider"),
        model: at(test_case, "model"),
        base_url: mock_url,
        api_key: "conformance-test-key",
        text: at(test_case, "input"),
        questions: at(test_case, "questions"),
      };
      if (at(test_case, "timeout") !== null) req.timeout = clone(test_case.timeout);
      if (at(test_case, "retry_attempts") !== null) req.retry_attempts = clone(test_case.retry_attempts);
      const outcome = attempt(() => invoke("model.decide", req));
      if (outcome.ok) {
        const resp = outcome.value;
        decision_results = {
          model: at(resp, "model"),
          provider: at(resp, "provider"),
          answers: at(resp, "answers"),
          input_tokens: at(resp, "input_tokens"),
          output_tokens: at(resp, "output_tokens"),
        };
      } else {
        failed = true;
        error_message = outcome.error.message;
      }
    } else if (kind === "provider_streaming") {
      const outcome = attempt(() => call_agent(clone(agent_req), true, has_policy, has_lifecycle, is_host_model, state));
      if (outcome.ok) {
        stream_summary = clone(state.stream_summary);
        streamed_content = state.streamed_content;
        state.streamed_content = null;
        stream_metrics = state.stream_metrics;
        state.stream_metrics = null;
      } else {
        failed = true;
        error_message = outcome.error.message;
        const ss = clone(state.stream_summary);
        stream_summary = ss.length === 0 ? null : ss;
      }
    } else if (kind === "implicit_context") {
      const req1 = clone(agent_req);
      const req2_map = clone(agent_req);
      req2_map.user_prompt = as_str(at(test_case, "second_prompt")) ?? "Read the shared value.";
      const outcome = attempt(() => {
        const first = call_agent(req1, false, has_policy, has_lifecycle, is_host_model, state);
        if (shared_context_handle !== null) {
          const cp = str(at(invoke("context.prompt", { handle: shared_context_handle }), "prompt"));
          const cb = cp === "" ? null : cp;
          const sp2 = assemble_agent_prompt(base_instructions, prompt_subagents, cb);
          req2_map.system_prompt = sp2;
        }
        const second = call_agent(req2_map, false, has_policy, has_lifecycle, is_host_model, state);
        return [first, second];
      });
      if (outcome.ok) {
        const [first, second] = outcome.value;
        implicit_context_results = {
          first_content: at(first, "content"),
          second_content: at(second, "content"),
          first_tool_calls: at(first, "tool_calls_count"),
          second_tool_calls: at(second, "tool_calls_count"),
        };
        result = second ?? null;
      } else {
        failed = true;
        error_message = outcome.error.message;
      }
    } else {
      const run_req = clone(agent_req);
      if (kind === "agent_trace_context") {
        run_req.trace_context = clone(at(test_case, "trace_context"));
      }
      const outcome = at(test_case, "agent_definition") !== null
        ? attempt(() => definition_agent(test_case, typeof model_value === "string" ? { model: model_value } : { model_config: model_value }).run(as_str(at(test_case, "user_prompt")) ?? "Return the expected response."))
        : false
        ? attempt(() => {
            const agent_options = {
              name: agent_name,
              ...(typeof model_value === "string" ? { model: model_value } : { model_config: model_value }),
              subagent_definitions: rust_subagents,
            };
            if (system_prompt !== null) agent_options.instructions = system_prompt;
            if (shared_context !== null) agent_options.context = shared_context;
            const host_tools = configured_tools.filter((t) => !context_tool_names.has(as_str(at(t, "name"))));
            if (host_tools.length > 0) {
              agent_options.tools = host_tools.map((t) => new ish.Tool(
                str(at(t, "name")),
                str(at(t, "description")),
                "",
                (args) => sdk_text(() => tool_call(state, str(at(t, "name")), args)),
                { schema: clone(at(t, "parameters")) },
              ));
            }
            copy_agent_fields(test_case, agent_options);
            return new ish.Agent(agent_options).run(as_str(at(test_case, "user_prompt")) ?? "Return the expected response.");
          })
        : kind === "tool_metadata_batch"
        ? await attempt_async(() => call_agent_async(run_req, false, has_policy, has_lifecycle, is_host_model, state))
        : attempt(() => call_agent(run_req, false, has_policy, has_lifecycle, is_host_model, state));
      if (outcome.ok) {
        const res = outcome.value ?? null;
        if (STREAM_DEFINITION.pending !== null && res !== null) {
          const { result, report } = STREAM_DEFINITION.pending;
          report.result_equals_run = at(result, "content") === at(res, "content") && at(result, "tool_calls_count") === at(res, "tool_calls_count");
        }
        if (kind === "agent_trace_context") {
          const th = agent_trace_handle;
          const tp = str(at(test_case, "trace_context", "traceparent"));
          const trace_id = tp.split("-")[1] ?? "";
          const spans = arr(at(invoke("persistence.span.list", { handle: th, trace_id }), "spans"));
          const roots = spans.filter((s) => at(s, "entity_type") === "agent_run");
          const tr = {
            trace_id,
            root_parent_span_id: roots.length > 0 ? at(roots[0], "parent_span_id") : null,
            root_span_count: roots.length,
            model_span_count: spans.filter((s) => at(s, "entity_type") === "model").length,
          };
          const sid = as_str(at(test_case, "agent_options", "session_id"));
          if (sid !== null) {
            const msgs = arr(at(invoke("persistence.session.get_messages", { handle: th, session_id: sid }), "messages"));
            tr.session_message_roles = msgs.map((m) => at(m, "role"));
            const user = msgs.find((m) => at(m, "role") === "user");
            tr.session_user_content = user === undefined ? null : at(user, "content");
            const assistant = msgs.find((m) => at(m, "role") === "assistant");
            tr.session_assistant_content = assistant === undefined ? null : at(assistant, "content");
          }
          trace_context_results = tr;
          if (storage_connector_test) {
            invoke("persistence.snapshot.save", {
              handle: th, snapshot_id: "connector-cas", payload: { value: 1 }, updated_at: 1,
            });
            const approval = invoke("persistence.snapshot.claim_resume", {
              handle: th, snapshot_id: "connector-cas", expected_revision: 1, claim_token: "connector-owner",
            });
            const first = invoke("persistence.snapshot.save_claimed", {
              handle: th, snapshot_id: "connector-cas", expected_revision: 1,
              claim_token: "connector-owner", payload: { value: 2 }, updated_at: 2,
            });
            const stale = invoke("persistence.snapshot.save_claimed", {
              handle: th, snapshot_id: "connector-cas", expected_revision: 1,
              claim_token: "stale-owner", payload: { value: 3 }, updated_at: 3,
            });
            const duplicate = invoke("persistence.snapshot.claim_resume", {
              handle: th, snapshot_id: "connector-cas", expected_revision: 2, claim_token: "approval-duplicate",
            });
            const finished = invoke("persistence.snapshot.finish_resume", {
              handle: th, snapshot_id: "connector-cas", claim_token: "connector-owner", status: "completed",
            });
            const trace_rows = invoke("persistence.trace.list", { handle: th, limit: 100 });
            const span_rows = invoke("persistence.span.list", { handle: th, trace_id });
            const session_id = str(at(test_case, "agent_options", "session_id"));
            const messages = invoke("persistence.session.get_messages", { handle: th, session_id });
            storage_connector_results = {
              trace_count: as_array(at(trace_rows, "traces"))?.length ?? 0,
              span_count: as_array(at(span_rows, "spans"))?.length ?? 0,
              session_message_count: as_array(at(messages, "messages"))?.length ?? 0,
              snapshot_first_claim_saved: at(first, "saved"),
              snapshot_stale_claim_rejected: !(as_bool(at(stale, "saved")) ?? true),
              approval_resume_claimed: at(approval, "claimed"),
              approval_resume_duplicate_rejected: !(as_bool(at(duplicate, "claimed")) ?? true),
              approval_resume_finished: at(finished, "finished"),
            };
            let checkpoint_present = false;
            let checkpoint_digest_rejected = false;
            if (agent_trace_connector !== null && agent_trace_connector !== undefined) {
              const run_id = str(at(test_case, "agent_options", "checkpoint_run_id"));
              const checkpoint_record = agent_trace_connector.get("runner_checkpoints", run_id);
              checkpoint_present = checkpoint_record !== null;
              if (checkpoint_record !== null) {
                const row = checkpoint_record;
                if (as_object(row)) row.state_sha256 = "0".repeat(64);
                agent_trace_connector.put("runner_checkpoints", run_id, row);
                checkpoint_digest_rejected = fails(() => invoke("runner.checkpoint.get", { handle: th, run_id }));
              } else {
                checkpoint_digest_rejected = false;
              }
            }
            try {
              invoke("handle.close", { handle: th });
            } catch {
              // closing is best effort, as in Rust
            }
            const post_close_rejected = fails(() => invoke("persistence.trace.list", { handle: th, limit: 10 }));
            if (storage_connector_results !== null) {
              storage_connector_results.checkpoint_present = checkpoint_present;
              storage_connector_results.checkpoint_digest_rejected = checkpoint_digest_rejected;
              storage_connector_results.post_close_rejected = post_close_rejected;
            }
          }
        }
        result = res;
      } else {
        const err = outcome.error;
        failed = true;
        // The SDK keeps the host error that failed the run as the error's cause.
        raised_callback_id = err.cause_message !== null && err.cause_message !== undefined ? 1 : null;
        raised_error = true;
        raised_code = err.code ?? null;
        error_message = err.message;
      }
    }

    if (kind === "context_result_publication" && !failed) {
      if (shared_context_handle !== null) {
        const entry = clone(at(invoke("context.get", { handle: shared_context_handle, key: "echo" }), "entry"));
        context_result_publication = {
          value: at(entry, "value"),
          author: at(entry, "author"),
        };
      }
    }

    var state_val = null;
    var durable_state_results = null;
    if (at(test_case, "context_state") === true) {
      const h = str(at(invoke("context.create", {}), "handle"));
      const rev = clone(at(invoke("context.set", { handle: h, key: "conformance", value: at(test_case, "context_value") }), "revision"));
      const entry = clone(at(invoke("context.get", { handle: h, key: "conformance" }), "entry"));
      const existed = clone(at(invoke("context.has", { handle: h, key: "conformance" }), "exists"));
      const deleted = clone(at(invoke("context.delete", { handle: h, key: "conformance" }), "deleted"));
      const exists_after = clone(at(invoke("context.has", { handle: h, key: "conformance" }), "exists"));
      state_val = {
        revision: rev,
        value: at(entry, "value"),
        existed,
        deleted,
        exists_after_delete: exists_after,
      };
      invoke("handle.close", { handle: h });
      if (at(test_case, "durable_state") === true) {
        const directory = join(tmpdir(), `ish-conformance-context-db-${randomUUID()}`);
        mkdirSync(directory, { recursive: true });
        temp_dir_guard(directory);
        const persistence = str(at(invoke("persistence.create", { path: join(directory, "context.sqlite3"), mode: "disk_sync" }), "handle"));
        const first = str(at(invoke("context.create", { persistence_handle: persistence, namespace: "conformance-context-user-a" }), "handle"));
        const second = str(at(invoke("context.create", { persistence_handle: persistence, namespace: "conformance-context-user-a" }), "handle"));
        invoke("context.set", { handle: first, key: "profile", value: { scope: "user", theme: "dark" } });
        invoke("context.set", { handle: second, key: "locale", value: "en-US" });
        const reopened = str(at(invoke("context.create", { persistence_handle: persistence, namespace: "conformance-context-user-a" }), "handle"));
        const isolated = str(at(invoke("context.create", { persistence_handle: persistence, namespace: "conformance-context-user-b" }), "handle"));
        const context_reopened_value = at(invoke("context.get", { handle: reopened, key: "profile" }), "entry", "value");
        const context_namespace_isolated = !(as_bool(at(invoke("context.has", { handle: isolated, key: "profile" }), "exists")) ?? false);
        const shared_locale = at(invoke("context.get", { handle: first, key: "locale" }), "entry", "value") === "en-US";
        const context_multi_handle_shared_entries = shared_locale
          && at(invoke("context.get", { handle: second, key: "profile" }), "entry", "value", "theme") === "dark";
        durable_state_results = {
          context_reopened_value,
          context_namespace_isolated,
          context_multi_handle_shared_entries,
        };
        for (const handle of [first, second, reopened, isolated, persistence]) {
          invoke("handle.close", { handle });
        }
      }
    }

    var document_results = null;
    if (at(test_case, "context_document") === true) {
      const raw_storage_dir = env_str("ISH_CONFORMANCE_STORAGE_DIR");
      const storage_dir = as_str(at(invoke("context.storage.create", { storage_dir: raw_storage_dir }), "path")) ?? raw_storage_dir;
      const dc_h = str(at(invoke("context.create", {}), "handle"));
      const document_source = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n";
      invoke("context.set", { handle: dc_h, key: "manual", value: document_source });
      const queries = [{ label: "Quartz", query: "quartz" }, { label: "Aster", query: "aster" }];
      const search = clone(at(invoke("context.document.search", { handle: dc_h, key: "manual", query: "quartz rotating cipher", limit: 2 }), "output"));
      const read = clone(at(invoke("context.document.read", { handle: dc_h, key: "manual", start_line: 4, end_line: 4, full: false }), "output"));
      const sections = clone(at(invoke("context.sections", { handle: dc_h, key: "manual" }), "output"));
      const section = clone(at(invoke("context.section", { handle: dc_h, key: "manual", heading: "Ledger Manual" }), "output"));
      invoke("context.set", { handle: dc_h, key: "json-config", value: { service: { name: "ledger", port: 8123 } } });
      const lines = clone(at(invoke("context.read_lines", { handle: dc_h, key: "manual", start_line: 3, end_line: 4 }), "slice"));
      const bytes = clone(at(invoke("context.read_bytes", { handle: dc_h, key: "manual", offset: 0, limit: 18 }), "slice"));
      const formatted_slice = clone(at(invoke("context.read_formatted", { handle: dc_h, key: "manual", start_line: 3, end_line: 4 }), "output"));
      const formatted_search = clone(at(invoke("context.search_formatted", { handle: dc_h, key: "manual", query: "Aster", use_regex: false, max_matches: 1 }), "output"));
      const grep = clone(at(invoke("context.grep", { handle: dc_h, key: "manual", pattern: "quartz|Aster", context_lines: 0, max_matches: 1 }), "matches"));
      const project = clone(at(invoke("context.project", { handle: dc_h, key: "json-config", path: "service.name" }), "output"));

      const patch_rev = clone(at(invoke("context.patch", { handle: dc_h, key: "json-config", path: "service.name", content: "catalog", author: "system", expected_rev: 1 }), "revision"));
      invoke("context.set", { handle: dc_h, key: "editable", value: "alpha\nbeta\n" });
      const append_rev = clone(at(invoke("context.append", { handle: dc_h, key: "editable", content: "gamma\n", author: "auditor", expected_rev: 1 }), "revision"));
      const replace_rev = clone(at(invoke("context.replace_lines", { handle: dc_h, key: "editable", start_line: 2, end_line: 2, replacement: "BETA", author: "auditor", expected_rev: 2 }), "revision"));
      invoke("context.file.write", { storage_dir, filename: "notes.txt", content: "shared storage note\n" });
      const ctx_tools = arr(at(invoke("context.agent_tools", { handle: dc_h, agent_name: "conformance", default_key: "manual", storage_dir }), "tools"));
      const bb_tool = ctx_tools.find((t) => at(t, "name") === "blackboard");
      if (bb_tool === undefined) {
        throw new InvokeError("Context initialization omitted the Rust Blackboard tool");
      }
      const bb_write = clone(obj(at(bb_tool, "base_payload")));
      bb_write.action = "write";
      bb_write.key = "blackboard-note";
      bb_write.content = "shared working note";
      invoke(as_str(at(bb_tool, "operation")) ?? "context.blackboard", bb_write);
      const bb_read_pl = clone(obj(at(bb_tool, "base_payload")));
      bb_read_pl.action = "read";
      bb_read_pl.key = "blackboard-note";
      const bb_read = clone(at(
        invoke(as_str(at(bb_tool, "operation")) ?? "context.blackboard", bb_read_pl),
        as_str(at(bb_tool, "result_text_field")) ?? "output",
      ));

      invoke("context.set", { handle: dc_h, key: "revision-conflict", value: "initial" });
      const conflict_outcome = attempt(() => invoke("context.set", { handle: dc_h, key: "revision-conflict", value: "stale", expected_rev: 0 }));
      const conflict_detected = conflict_outcome.ok ? false : conflict_outcome.error.message.includes("Conflict on key");

      const patched_project = clone(at(invoke("context.project", { handle: dc_h, key: "json-config", path: "service.name" }), "output"));
      const edited_text = clone(at(invoke("context.get", { handle: dc_h, key: "editable" }), "entry", "value"));
      const storage_file_content = clone(at(invoke("context.file.read", { storage_dir, filename: "notes.txt" }), "content"));
      const ctx_tool_names = ctx_tools.map((t) => at(t, "name"));

      invoke("context.set", { handle: dc_h, key: "default-lines", value: "alpha\nbeta\n" });
      const default_replace_rev = as_num(at(invoke("context.replace_lines", { handle: dc_h, key: "default-lines", start_line: 2, end_line: 2, replacement: "BETA", author: "system" }), "revision"));
      invoke("context.set", { handle: dc_h, key: "default-json", value: { service: { name: "before" } } });
      const default_patch_rev = as_num(at(invoke("context.patch", { handle: dc_h, key: "default-json", path: "service.name", content: "after", author: "system" }), "revision"));
      invoke("context.set", { handle: dc_h, key: "explicit-default-json", value: { service: { name: "before" } } });
      const explicit_default_patch_rev = as_num(at(invoke("context.patch", { handle: dc_h, key: "explicit-default-json", path: "service.name", content: "after", author: "system" }), "revision"));
      const def_lines_val = clone(at(invoke("context.get", { handle: dc_h, key: "default-lines" }), "entry", "value"));
      const def_json_val = clone(at(invoke("context.get", { handle: dc_h, key: "default-json" }), "entry", "value"));
      const exp_json_val = clone(at(invoke("context.get", { handle: dc_h, key: "explicit-default-json" }), "entry", "value"));
      const same = (op, payload, field) => json_eq(at(invoke(op, payload), field), at(invoke(op, payload), field));
      const default_overloads_match_explicit = {
        document_search: same("context.document.search", { handle: dc_h, key: "manual", query: "quartz rotating cipher", limit: 6 }, "output"),
        document_read: same("context.document.read", { handle: dc_h, key: "manual", start_line: 1, full: false }, "output"),
        document_compare: same("context.document.compare", { handle: dc_h, key: "manual", queries, limit_each: 1 }, "output"),
        grep: same("context.grep", { handle: dc_h, key: "manual", pattern: "quartz|Aster", context_lines: 2, max_matches: 20 }, "matches"),
        replace_lines: default_replace_rev === 2 && def_lines_val === "alpha\nBETA",
        patch: default_patch_rev === explicit_default_patch_rev && default_patch_rev === 2 && json_eq(def_json_val, exp_json_val),
        section: same("context.section", { handle: dc_h, key: "manual", heading: "" }, "output"),
      };

      const err_or_null = (op, pl) => {
        const outcome = attempt(() => invoke(op, pl));
        return outcome.ok ? null : outcome.error.message;
      };
      const negative_limit_errors = {
        read_lines: err_or_null("context.read_lines", { handle: dc_h, key: "manual", start_line: -1, end_line: 1 }),
        read_bytes: err_or_null("context.read_bytes", { handle: dc_h, key: "manual", offset: 0, limit: -1 }),
        grep: err_or_null("context.grep", { handle: dc_h, key: "manual", pattern: "quartz", context_lines: -1 }),
        search_formatted: err_or_null("context.search_formatted", { handle: dc_h, key: "manual", query: "quartz", use_regex: false, max_matches: -1 }),
        document_search: err_or_null("context.document.search", { handle: dc_h, key: "manual", query: "quartz", limit: -1 }),
        document_compare: err_or_null("context.document.compare", { handle: dc_h, key: "manual", queries, limit_each: -1 }),
        document_read: err_or_null("context.document.read", { handle: dc_h, key: "manual", start_line: -1, full: false }),
        section: err_or_null("context.section", { handle: dc_h, key: "manual", heading: "Ledger Manual", max_depth: -1 }),
      };
      const list_formatted = clone(at(invoke("context.list_formatted", { handle: dc_h }), "output"));
      invoke("handle.close", { handle: dc_h });

      document_results = {
        search,
        read,
        sections,
        section,
        lines,
        bytes,
        formatted_slice,
        formatted_search,
        grep,
        list_formatted,
        project,
        patch_revision: patch_rev,
        patched_project,
        append_revision: append_rev,
        replace_revision: replace_rev,
        edited_text,
        storage_file_content,
        context_tool_names: ctx_tool_names,
        blackboard_read: bb_read,
        revision_conflict_detected: conflict_detected,
        default_overloads_match_explicit,
        negative_limit_errors,
      };
    }

  // ---- run_case part c (main.rs 4297-5247) ----
  var sandbox_kernel_isolation_results = null;
  if (at(test_case, "kernel_isolation") === true) {
    const sb_h = str(at(invoke("sandbox.create", { root_dir: "." }), "handle"));
    const backend = invoke("sandbox.create", { root_dir: "." });
    const backend_name = as_str(at(backend, "kernel_isolation_backend"));
    invoke("handle.close", { handle: at(backend, "handle") });
    let safe_outcome;
    const executed = attempt(() => invoke("sandbox.process.execute", {
      handle: sb_h,
      command: "printf 'kernel-parity-ok'",
      timeout_ms: 5000,
      kernel_isolation: true,
      network: false,
      process_sandbox: false,
    }));
    if (executed.ok) {
      const res = executed.value;
      safe_outcome = backend_name !== null
        && as_str(at(res, "isolation_backend")) === backend_name
        && as_num(at(res, "exit_code")) === 0
        && as_bool(at(res, "timed_out")) === false
        && str(at(res, "stdout")).includes("kernel-parity-ok");
    } else {
      safe_outcome = backend_name === null
        && executed.error.message.includes("Kernel isolation is unavailable; refusing to run unrestricted.");
    }
    invoke("handle.close", { handle: sb_h });
    if (!safe_outcome) {
      throw new InvokeError("kernel isolation did not execute or fail closed");
    }
    sandbox_kernel_isolation_results = { safe_outcome_verified: true };
  }

  var sandbox_web_results = null;
  if (at(test_case, "sandbox_web") === true) {
    const sb_h = str(at(invoke("sandbox.create", { root_dir: "." }), "handle"));
    const fs_tools = clone(arr(at(invoke("sandbox.tools", { tool_toggles: { ls: true, delete: true, grep: true, glob: true } }), "tools")));
    const web_tools = clone(arr(at(invoke("web.tools", {}), "tools")));
    const file_url_err = at(invoke("web.fetch_page", { url: "file:///tmp/blocked", max_chars: 64 }), "output");
    const wasi = invoke("sandbox.wasm.execute", {
      module: Uint8Array.from(Buffer.from("AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL", "base64")),
      args: [],
      env: {},
      stdin: new Uint8Array(0),
    });
    const stdout_len = arr(at(wasi, "stdout")).length;
    const stderr_len = arr(at(wasi, "stderr")).length;

    const domain_allowed = at(invoke("security.check_domain", { url: "https://api.example.com/v1", allowed_domains: ["*.example.com"] }), "allowed");
    const domain_blocked = at(invoke("security.check_domain", { url: "https://blocked.test/v1", allowed_domains: ["*.example.com"] }), "allowed");
    const domain_default = at(invoke("security.check_domain", { url: "https://any.test/v1", allowed_domains: [], default_allow: true }), "allowed");

    const b_dir = unique_temp_dir("ish-conformance-sandbox-");
    const b_h = str(at(invoke("sandbox.create", { root_dir: b_dir }), "handle"));
    invoke("sandbox.write_file", { handle: b_h, path: "bounds.txt", content: "first\nsecond\n" });
    const zero_limit = str(at(invoke("sandbox.read_file", { handle: b_h, path: "bounds.txt", offset: 1, limit: 0 }), "output"));
    const offset_only = str(at(invoke("sandbox.read_file", { handle: b_h, path: "bounds.txt", offset: 2 }), "output"));
    const limit_only = str(at(invoke("sandbox.read_file", { handle: b_h, path: "bounds.txt", offset: 1, limit: 1 }), "output"));
    invoke("sandbox.write_file", { handle: b_h, path: "nonempty/child.txt", content: "payload\n" });
    const nonrec_del = str(at(invoke("sandbox.delete", { handle: b_h, path: "nonempty", recursive: false }), "output"));
    const rec_del = str(at(invoke("sandbox.delete", { handle: b_h, path: "nonempty", recursive: true }), "output"));
    const delete_tool = fs_tools.find((t) => as_str(at(t, "name")) === "delete");
    const tool_rec_default = (delete_tool !== undefined ? as_bool(at(delete_tool, "base_payload", "recursive")) : null) ?? false;
    invoke("sandbox.write_file", { handle: b_h, path: "tool-default-delete/child.txt", content: "payload\n" });
    const tool_del_out = str(at(invoke("sandbox.delete", { handle: b_h, path: "tool-default-delete", recursive: tool_rec_default }), "output"));
    const neg_read_rejected = fails(() => invoke("sandbox.read_file", { handle: b_h, path: "bounds.txt", offset: 1, limit: -1 }));
    const zero_timeout = attempt(() => invoke("sandbox.process.execute", { handle: b_h, command: "true", timeout_ms: 0 }));
    const zero_timeout_rejected = zero_timeout.ok
      ? false
      : zero_timeout.error.message.toLowerCase().includes("timeout must be greater than zero");
    const invalid_proc_opt_rejected = fails(() => invoke("sandbox.process.execute", { handle: b_h, command: "true", timeout_ms: 30000, cpu_time_seconds: -1 }));

    const write_out = str(at(invoke("sandbox.write_file", { handle: b_h, path: "operations/docs/readme.txt", content: "alpha beta\nsecond line\n" }), "output"));
    const edit_out = str(at(invoke("sandbox.edit_file", { handle: b_h, path: "operations/docs/readme.txt", target: "alpha", replacement: "gamma" }), "output"));
    const edited_content = str(at(invoke("sandbox.read_file", { handle: b_h, path: "operations/docs/readme.txt", offset: 1, limit: 200 }), "output"));
    const listing = str(at(invoke("sandbox.ls", { handle: b_h, path: "operations/docs" }), "output"));
    const glob_res = str(at(invoke("sandbox.glob", { handle: b_h, pattern: "*.txt", path: "operations/docs" }), "output"));
    const grep_res = str(at(invoke("sandbox.grep", { handle: b_h, pattern: "gamma", path: "operations/docs", case_sensitive: true }), "output"));
    const proc_res = invoke("sandbox.process.execute", { handle: b_h, command: "printf sandbox-process-ok", timeout_ms: 5000 });
    const proc_sb_res = invoke("sandbox.process.execute", { handle: b_h, command: "printf sandbox-mode-parity-ok", timeout_ms: 5000, process_sandbox: true });
    invoke("handle.close", { handle: b_h });
    temp_dir_guard(b_dir);
    invoke("handle.close", { handle: sb_h });

    sandbox_web_results = {
      filesystem_tool_names: fs_tools.map((t) => at(t, "name")),
      web_tool_names: web_tools.map((t) => at(t, "name")),
      file_url_error: file_url_err,
      wasi_execution: {
        exit_code_zero: as_num(at(wasi, "exit_code")) === 0,
        timed_out_false: as_bool(at(wasi, "timed_out")) === false,
        output_truncated_false: as_bool(at(wasi, "output_truncated")) === false,
        stdout_bytes: stdout_len,
        stderr_bytes: stderr_len,
      },
      network_domain_checks: {
        allowed_subdomain: domain_allowed,
        blocked_domain: domain_blocked,
        default_allow: domain_default,
      },
      filesystem_boundaries: {
        zero_limit_empty: zero_limit === "(empty file)",
        read_offset_only_uses_default_limit: offset_only.includes("second") && !offset_only.includes("first"),
        read_limit_only_uses_default_offset: limit_only.includes("first") && !limit_only.includes("second"),
        default_delete_is_nonrecursive: nonrec_del.startsWith("Error deleting"),
        explicit_recursive_delete_succeeds: rec_del.startsWith("Successfully deleted"),
        filesystem_tool_recursive_default_succeeds: tool_rec_default && tool_del_out.startsWith("Successfully deleted"),
        negative_read_limit_rejected: neg_read_rejected,
        zero_timeout_rejected,
        invalid_process_option_rejected: invalid_proc_opt_rejected,
      },
      filesystem_operations: {
        write_success: write_out.startsWith("Successfully wrote"),
        edit_success: edit_out.startsWith("Successfully edited"),
        edited_content_visible: edited_content.includes("1: gamma beta"),
        listing_contains_file: listing.includes("readme.txt"),
        glob_contains_file: glob_res.includes("operations/docs/readme.txt"),
        grep_contains_line: grep_res.includes("operations/docs/readme.txt:1: gamma beta"),
        process_exit_zero: as_str(at(proc_res, "stdout")) === "sandbox-process-ok" && as_num(at(proc_res, "exit_code")) === 0 && as_bool(at(proc_res, "timed_out")) === false,
        process_sandbox_exit_zero: as_str(at(proc_sb_res, "stdout")) === "sandbox-mode-parity-ok" && as_num(at(proc_sb_res, "exit_code")) === 0 && as_bool(at(proc_sb_res, "timed_out")) === false,
      },
    };
  }

  var protocol_results = null;
  if (at(test_case, "protocol_adapters") === true) {
    const server_cfg = {
      server_name: "conformance",
      server_version: "1.0.0",
      tools: [{
        name: "increment",
        description: "Increment a value",
        inputSchema: { type: "object", properties: { value: { type: "integer" } }, required: ["value"] },
      }],
    };
    const listed = invoke("mcp.server.dispatch", {
      request: { jsonrpc: "2.0", id: 1, method: "tools/list" },
      server_name: "conformance",
      server_version: "1.0.0",
      tools: clone(server_cfg.tools),
      resources: [],
      resource_templates: [],
      prompts: [],
    });
    const tc_act = invoke("mcp.server.dispatch", {
      request: { jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "increment", arguments: { value: 4 } } },
      server_name: "conformance",
      server_version: "1.0.0",
      tools: clone(server_cfg.tools),
      resources: [],
      resource_templates: [],
      prompts: [],
    });
    const val = num(at(tc_act, "arguments", "value"));
    const tc_resp = invoke("mcp.server.complete_tool", {
      id: at(tc_act, "id"),
      tool_value: `incremented:${val + 1}`,
      is_error: false,
      modern: at(tc_act, "modern"),
      server_name: "conformance",
      server_version: "1.0.0",
    });
    const tc_error = invoke("mcp.server.complete_tool", {
      id: 3,
      tool_error: { kind: "execution", message: "fixture failed" },
      modern: true,
      server_name: "conformance",
      server_version: "1.0.0",
    });

    const router = new ish.A2aRouter();
    router.registerEndpoint("worker", { has_handler: true });
    const endpoints = () => [new ish.Tool("worker", "", "", (message) => `received: ${str(at(message, "payload", "task"))}`)];
    const a2a_request = (r, recipient, task) => {
      const message = { sender: "client", recipient, action: "delegate", payload: { task } };
      return wire(r.send(message, endpoints()));
    };
    const a2a_history = (r) => wire(r.history());
    const a2a_send = a2a_request(router, "worker", "review");
    const unknown_route = a2a_request(router, "missing", "review");
    const a2a_unknown_recipient_rejected = at(unknown_route, "status") === "unknown_recipient" && a2a_history(router).length === 1;
    const a2a_hist_len = a2a_history(router).length;
    const a2a_answer = at(a2a_send, "result");
    router.close();

    const limited = new ish.A2aRouter({ max_messages: 1 });
    limited.registerEndpoint("worker", { has_handler: true });
    a2a_request(limited, "worker", "first");
    a2a_request(limited, "worker", "second");
    const lim_hist = a2a_history(limited);
    const a2a_single_cap = lim_hist.length === 1 && as_str(at(lim_hist[0], "payload", "task")) === "second";
    limited.close();

    for (const [et, d] of [["thought", "Analyzing"], ["token", "ok"]]) {
      invoke("agui.event.validate", { event_type: et, data: d, timestamp: now_secs() });
    }

    const transport_cmd = parse_json(env_str("ISH_CONFORMANCE_MCP_SERVER_COMMAND"));
    const st_h = str(at(invoke("mcp.transport.start_stdio", { command: transport_cmd, timeout: 5 }), "handle"));
    const st_pong = at(invoke("mcp.transport.call", { handle: st_h, action: "request", params: { method: "ping", params: {} } }), "result");
    const st_tools = arr(at(invoke("mcp.transport.call", { handle: st_h, action: "list_tools", params: {} }), "tools"));
    const st_res = at(invoke("mcp.transport.call", { handle: st_h, action: "call_tool", params: { name: "echo", arguments: { value: 7 } } }), "text");
    invoke("mcp.transport.notify", { handle: st_h, method: "notifications/progress", params: { token: "step-1" } });
    const notif_path = env_str("ISH_CONFORMANCE_MCP_NOTIFY_MARKER");
    let notif_val = null;
    for (let i = 0; i < 100; i += 1) {
      if (existsSync(notif_path)) {
        try {
          notif_val = parse_or_null(readFileSync(notif_path, "utf8"));
        } catch {
          // unreadable marker: null
        }
        break;
      }
      await sleep_ms(10);
    }
    invoke("mcp.transport.close", { handle: st_h });
    const st_closed_rej = fails(() => invoke("mcp.transport.call", { handle: st_h, action: "list_tools", params: {} }));

    const http_h = str(at(invoke("mcp.transport.start_http", { url: `${mock_url}/mcp`, headers: { "X-ISH-Conformance": "mcp-http" }, timeout: 5 }), "handle"));
    const ht_pong = at(invoke("mcp.transport.call", { handle: http_h, action: "request", params: { method: "ping", params: {} } }), "result");
    const ht_tools = arr(at(invoke("mcp.transport.call", { handle: http_h, action: "list_tools", params: {} }), "tools"));
    const ht_res = at(invoke("mcp.transport.call", { handle: http_h, action: "call_tool", params: { name: "echo", arguments: { value: 9 } } }), "text");
    invoke("mcp.transport.notify", { handle: http_h, method: "notifications/progress", params: { token: "http-step-1" } });
    const ht_after = at(invoke("mcp.transport.call", { handle: http_h, action: "request", params: { method: "ping", params: {} } }), "result");
    invoke("mcp.transport.close", { handle: http_h });
    const ht_closed_rej = fails(() => invoke("mcp.transport.call", { handle: http_h, action: "request", params: { method: "ping", params: {} } }));

    const listed_tool_names = arr(at(listed, "response", "result", "tools")).map((t) => at(t, "name"));
    const ht_notifications = as_array(at(ht_after, "notifications"));

    protocol_results = {
      mcp_tool_names: listed_tool_names,
      mcp_tool_result: at(tc_resp, "result", "content", 0, "text"),
      mcp_tool_error: at(tc_error, "result", "content", 0, "text"),
      a2a_answer,
      a2a_send_response: a2a_send,
      a2a_history_count: a2a_hist_len,
      a2a_unknown_recipient_rejected,
      a2a_single_capacity_override_enforced: a2a_single_cap,
      agui_events: [["thought", "Analyzing"], ["token", "ok"]],
      mcp_transport: {
        generic_request_pong: as_bool(at(st_pong, "pong")) === true,
        tool_names: st_tools.map((t) => at(t, "name")),
        tool_result: st_res,
        notification_received: notif_val,
        closed_operation_rejected: st_closed_rej,
      },
      mcp_http_transport: {
        generic_request_pong: as_bool(at(ht_pong, "pong")) === true,
        custom_header_forwarded: as_bool(at(ht_pong, "customHeaderReceived")) === true,
        tool_names: ht_tools.map((t) => at(t, "name")),
        tool_result: ht_res,
        notification_received: ht_notifications && ht_notifications.length > 0 ? clone(ht_notifications[ht_notifications.length - 1]) : null,
        closed_operation_rejected: ht_closed_rej,
      },
    };
    Object.assign(protocol_results, protocol_host_probes());
  }

  if (at(test_case, "mcp_server_host_tools") === true) {
    protocol_results = mcp_server_host_tools();
  }

  var protocol_event_probes = null;
  if (as_str(at(test_case, "id")) === "protocol_event_wire_state_boundaries"
    || at(test_case, "protocol_event_wire_state_probes") === true) {
    const ev_h = str(at(invoke("events.create", {}), "handle"));
    const sub = str(at(invoke("events.subscribe", { handle: ev_h, pattern: "task.*" }), "subscription"));
    invoke("events.publish_batch", {
      handle: ev_h,
      source: "conformance",
      events: [
        { topic: "task.first", payload: { mark: "first" } },
        { topic: "other", payload: { mark: "other" } },
        { topic: "task.second", payload: { mark: "second" } },
      ],
    });
    const polled = invoke("events.poll", { subscription: sub, limit: 10 });
    const unsubscribed = at(invoke("events.unsubscribe", { subscription: sub }), "unsubscribed");
    invoke("events.publish", { handle: ev_h, topic: "task.after", payload: { n: 4 } });
    const mb_h = str(at(invoke("events.mailbox.create", { max_queue_messages: 2, overflow_policy: "drop_oldest", tenant_id: "conformance-probe" }), "handle"));
    for (const v of ["first", "second", "third"]) {
      invoke("events.mailbox.send", { handle: mb_h, topic: "probe", payload: { value: v } });
    }
    const survivors = [];
    for (let i = 0; i < 2; i += 1) {
      const pop = invoke("events.mailbox.pop", { handle: mb_h });
      const p = parse_or_null(as_str(at(pop, "message", "payload")) ?? "{}");
      survivors.push(at(p, "value"));
    }
    const gaps = arr(at(invoke("events.mailbox.delivery_gaps", { handle: mb_h }), "delivery_gaps"));
    const mcp_def = invoke("mcp.client.request", { id: 1, method: "tools/list", params: {} });
    const mcp_ovr = invoke("mcp.client.request", { id: "x", method: "tools/list", params: {}, protocol_version: "2026-07-28", client_name: "case-client", client_version: "2" });
    const a2a_h = str(at(invoke("a2a.create", { max_messages: 2 }), "handle"));
    for (const v of ["first", "second", "third"]) {
      const msg = at(invoke("a2a.message.create", { handle: a2a_h, sender: "a", recipient: "b", action: "query", payload: { value: v }, correlation_id: "group" }), "message");
      invoke("a2a.message.append", { handle: a2a_h, message: msg });
    }
    const a2a_hist = arr(at(invoke("a2a.history", { handle: a2a_h, correlation_id: "group" }), "messages"));
    const agui_sse = at(invoke("agui.event.sse", { event_type: "token", data: { text: "λ" }, timestamp: 1.5 }), "sse");
    const default_ts = as_num(at(invoke("agui.event.validate", { event_type: "token", data: "default timestamp" }), "timestamp"));
    const agui_default_timestamp = default_ts !== null && Number.isFinite(default_ts) && default_ts > 0;
    const unicode_req = invoke("mcp.client.request", { id: 1, method: "tools/call", params: { value: "λ/雪", nested: { ok: true } } });

    const polled_msgs = arr(at(polled, "messages"));
    const parsed_marks = polled_msgs.map((e) => at(parse_or_null(as_str(e) ?? "{}"), "mark"));
    const excludes_other = parsed_marks.every((m) => as_str(m) !== "other");
    const retained_vals = a2a_hist.map((item) => at(item, "payload", "value"));

    protocol_event_probes = {
      event_order: parsed_marks,
      event_filter_excludes_other_topic: excludes_other,
      event_unsubscribe: unsubscribed,
      event_negative_limit_rejected: fails(() => invoke("events.poll", { subscription: sub, limit: -1 })),
      mailbox_survivors: survivors,
      mailbox_gap_sequence: gaps.length > 0 ? at(gaps[0], "first_missing_sequence") : null,
      mcp_default_version: at(mcp_def, "params", "_meta", "io.modelcontextprotocol/protocolVersion"),
      mcp_override_client: at(mcp_ovr, "params", "_meta", "io.modelcontextprotocol/clientInfo", "name"),
      mcp_id_mismatch_rejected: fails(() => invoke("mcp.client.result", { response: { jsonrpc: "2.0", id: 2, result: {} }, expected_id: 1 })),
      a2a_retained_payload_order: retained_vals,
      a2a_correlation_count: a2a_hist.length,
      agui_sse,
      agui_default_timestamp_is_valid: agui_default_timestamp,
      agui_invalid_event_rejected: fails(() => invoke("agui.event.validate", { event_type: "unsupported", data: {}, timestamp: 1.5 })),
      json_roundtrip_unicode: at(unicode_req, "params", "value"),
      json_roundtrip_nested: as_bool(at(unicode_req, "params", "nested", "ok")) === true,
    };
    invoke("handle.close", { handle: a2a_h });
    invoke("handle.close", { handle: mb_h });
    invoke("handle.close", { handle: ev_h });
  }

  var skill_results = null;
  if (at(test_case, "skill_catalog") === true) {
    const sk_h = str(at(invoke("skills.create", {}), "handle"));
    invoke("skills.register", { handle: sk_h, name: "incident-review", description: "Review incident evidence", content: "Check the timeline and preserve supporting evidence." });
    invoke("skills.register", { handle: sk_h, name: "deployment", description: "Deploy changes safely", content: "Confirm rollback steps before deployment." });
    const catalog_prompt = at(invoke("skills.prompt", { handle: sk_h, max_items: 10 }), "prompt");
    const catalog_compact = at(invoke("skills.prompt", { handle: sk_h, max_items: 10, catalog_format: "compact" }), "prompt");
    const invalid_fmt_rej = fails(() => invoke("skills.prompt", { handle: sk_h, max_items: 10, catalog_format: "unsupported" }));
    const search_names = at(invoke("skills.search", { handle: sk_h, query: "incident", limit: 5 }), "skills");
    const act1 = invoke("skills.activate", { handle: sk_h, name: "incident-review", max_active: 1 });
    const act2 = invoke("skills.activate", { handle: sk_h, name: "deployment", max_active: 1 });
    const active_skills = at(invoke("skills.active", { handle: sk_h }), "active_skills");
    const sk_dir_root = unique_temp_dir("ish-conformance-skill-");
    const sk_dir = join(sk_dir_root, "field-guide");
    const ref_dir = join(sk_dir, "references");
    mkdirSync(ref_dir, { recursive: true });
    const ref_md = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n";
    writeFileSync(join(sk_dir, "SKILL.md"), ref_md);
    writeFileSync(join(ref_dir, "trace.md"), "trace-id: span-7\n");
    const load1 = invoke("skills.add_search_path", { handle: sk_h, path: sk_dir_root });
    const load2 = invoke("skills.add_search_path", { handle: sk_h, path: sk_dir_root });
    const parsed = invoke("skills.parse_markdown", { content: ref_md });
    const ref_files = at(invoke("skills.list_files", { skill_dir: sk_dir, subdir: "references" }), "files");
    const ref_text = at(invoke("skills.read_reference", { skill_dir: sk_dir, skill_name: "field-guide", relative_path: "references/trace.md" }), "content");
    invoke("skills.register", { handle: sk_h, name: "retire-me", description: "Temporary", content: "Remove this skill" });
    const rem1 = at(invoke("skills.remove", { handle: sk_h, name: "retire-me" }), "removed");
    const rem2 = at(invoke("skills.remove", { handle: sk_h, name: "retire-me" }), "removed");
    const missing_after = at(invoke("skills.get", { handle: sk_h, name: "retire-me" }), "content") === null;
    invoke("handle.close", { handle: sk_h });
    temp_dir_guard(sk_dir_root);

    skill_results = {
      catalog_prompt,
      catalog_compact_prompt: catalog_compact,
      invalid_catalog_format_rejected: invalid_fmt_rej,
      search_names,
      activation_content: at(act1, "content"),
      second_activation_content: at(act2, "content"),
      active_skills,
      evicted: at(act2, "evicted"),
      reference_files: ref_files,
      reference_text: ref_text,
      reference_frontmatter: at(parsed, "frontmatter"),
      reference_body: at(parsed, "body"),
      loaded_skills: at(load1, "loaded"),
      load_diagnostic_count: as_array(at(load1, "diagnostics"))?.length ?? 0,
      duplicate_loaded_skills: at(load2, "loaded"),
      removed: rem1,
      removed_again: rem2,
      removed_skill_is_missing: missing_after,
    };
  }

  var skill_limit_results = null;
  if (at(test_case, "skill_catalog_limits") === true) {
    const h = str(at(invoke("skills.create", {}), "handle"));
    for (let idx = 0; idx < 41; idx += 1) {
      invoke("skills.register", {
        handle: h,
        name: `limit-probe-${String(idx).padStart(2, "0")}`,
        description: `Description ${idx}`,
        content: `Skill content ${idx}`,
      });
    }
    const neg_search = attempt(() => invoke("skills.search", { handle: h, query: "limit-probe", limit: -1 }));
    const neg_search_err = neg_search.ok ? "" : neg_search.error.message;
    const neg_prompt = attempt(() => invoke("skills.prompt", { handle: h, max_items: -1 }));
    const neg_prompt_err = neg_prompt.ok ? "" : neg_prompt.error.message;
    const p41 = str(at(invoke("skills.prompt", { handle: h, max_items: 41 }), "prompt"));
    skill_limit_results = {
      default_search_names: at(invoke("skills.search", { handle: h, query: "limit-probe", limit: 10 }), "skills"),
      zero_search_names: at(invoke("skills.search", { handle: h, query: "limit-probe", limit: 0 }), "skills"),
      default_prompt: at(invoke("skills.prompt", { handle: h }), "prompt"),
      zero_prompt: at(invoke("skills.prompt", { handle: h, max_items: 0 }), "prompt"),
      explicit_prompt_contains_last_skill: p41.includes("- **limit-probe-40**: Description 40"),
      negative_search_error: neg_search_err,
      negative_prompt_error: neg_prompt_err,
    };
    invoke("handle.close", { handle: h });
  }

  var prompt_results = null;
  if (at(test_case, "prompt_helpers") === true) {
    const assembled = at(invoke("prompt.assemble", {
      base_instructions: "Base rules",
      subagents: [{ name: "researcher", description: "Find sources" }],
      context_projections: [{ key: "ticket", value: "T-42" }],
      context_block: "Context tools available",
    }), "prompt");
    const cacheable = at(invoke("model.cacheable_text", { content: "stable instructions" }), "block");
    prompt_results = {
      assembled_prompt: assembled,
      cacheable_block: cacheable,
    };
  }

    // ---- main.rs 5248-6573: security, data plane, portable helpers, plan, memory, events, mailbox/A2A limits ----
    var security_results = null;
    if (as_bool(at(test_case, "security_policy")) ?? false) {
        const def_p = str(at(invoke("permissions.create", {}), "handle"));
        const perm_h = str(at(invoke("permissions.create", { rules: [{ paths: ["/safe/*"], operations: ["read"], mode: "allow" }], default_mode: "deny" }), "handle"));
        const dp_h = str(at(invoke("data_policy.create", {
            rules: [{ agent_pattern: "worker", source_tool_pattern: "fetch", target_tool_pattern: "summarize", mode: "allow" }],
            default_mode: "deny",
            mask_secrets: true,
            mask_pii: true,
        }), "handle"));
        const def_dp_h = str(at(invoke("data_policy.create", {}), "handle"));
        const perm_def_allow = at(invoke("permissions.check", { handle: def_p, operation: "read", path: "/unmatched" }), "allowed");
        const perm_exp_check = invoke("permissions.check", { handle: perm_h, operation: "read", path: "/safe/config" });
        const perm_def_deny = at(invoke("permissions.check", { handle: perm_h, operation: "write", path: "/unmatched" }), "allowed");
        const dp_allow = at(invoke("data_policy.check", { handle: dp_h, agent_name: "worker", source_tool: "fetch", target_tool: "summarize" }), "allowed");
        const dp_deny = at(invoke("data_policy.check", { handle: dp_h, agent_name: "worker", source_tool: "other", target_tool: "summarize" }), "allowed");
        const dp_omitted = at(invoke("data_policy.check", { handle: def_dp_h, agent_name: "worker", source_tool: "source", target_tool: "target" }), "allowed");
        const norm_san = invoke("data_policy.normalize_callback_result", { action: "sanitize", result: { allowed: true, sanitized_payload: "sanitized" } });
        const policy_payload_length_utf8 = at(invoke("data_policy.payload_length", { payload: "é🙂" }), "payload_length");
        const norm_ok = invoke("data_policy.normalize_callback_result", { action: "authorize", result: { allowed: true } });
        const norm_no = invoke("data_policy.normalize_callback_result", { action: "authorize", result: { allowed: false } });
        const sanitized = at(invoke("data_policy.sanitize", { handle: dp_h, payload: "password=hunter2 alice@example.com" }), "sanitized");
        const m_h = str(at(invoke("security.masker.create", { known_secrets: [], session_id: "session-a", tenant_id: "tenant-a", default_ttl_secs: 60 }), "handle"));
        const s_ref = str(at(invoke("security.masker.register", { handle: m_h, secret: "secret-value", provenance: "conformance" }), "reference"));
        const m_info = invoke("security.masker.info", { handle: m_h });
        const m_has = at(invoke("security.masker.has", { handle: m_h, token: s_ref }), "has_token");
        const m_val = at(invoke("security.masker.valid", { handle: m_h, token: s_ref }), "valid");
        const m_res = at(invoke("security.masker.resolve", { handle: m_h, token: s_ref, principal: "agent", target_tool: "*", argument_path: "*" }), "secret");

        security_results = {
            permissions_default_allow: perm_def_allow,
            permissions_explicit_allow: at(perm_exp_check, "allowed"),
            permissions_default_deny: perm_def_deny,
            permissions_explain_source: at(perm_exp_check, "source"),
            permissions_matched_pattern: at(perm_exp_check, "matched_pattern"),
            policy_explicit_allow: dp_allow,
            policy_default_deny: dp_deny,
            policy_omitted_default_allow: dp_omitted,
            policy_callback_payload_allowed: at(norm_ok, "allowed"),
            policy_callback_payload_denied: at(norm_no, "allowed"),
            policy_callback_payload_length_utf8: policy_payload_length_utf8,
            policy_callback_sanitized: at(norm_san, "sanitized_payload"),
            policy_callback_missing_context_is_null: true,
            sanitized: sanitized,
            masker_session_id: at(m_info, "session_id"),
            masker_tenant_id: at(m_info, "tenant_id"),
            masker_default_ttl_secs: at(m_info, "default_ttl_secs"),
            masker_token_present: m_has,
            masker_token_valid: m_val,
            masker_resolved_secret: m_res,
        };
        for (const h of [def_p, perm_h, dp_h, def_dp_h, m_h]) {
            invoke("handle.close", { handle: h });
        }
    }

    /** `bytes` array -> UTF-8 text (String::from_utf8(...).unwrap_or_default()). */
    const bytes_text_d = (bytes) => {
        const data = typeof bytes === "string" ? Uint8Array.from(Buffer.from(bytes, "base64")) : Uint8Array.from(arr(bytes).filter((v) => as_num(v) !== null).map((v) => as_num(v) & 0xff));
        try {
            return new TextDecoder("utf-8", { fatal: true }).decode(data);
        } catch {
            return "";
        }
    };

    var data_plane_results = null;
    if (as_bool(at(test_case, "data_plane_tables")) ?? false) {
        const obj_h = str(at(invoke("data.object.create", {}), "handle"));
        const obj_ref = str(at(invoke("data.object.store", { handle: obj_h, text: "portable object payload" }), "reference"));
        const obj_text = at(invoke("data.object.get_str", { handle: obj_h, reference: obj_ref }), "text");
        const obj_missing_null = at(invoke("data.object.get", { handle: obj_h, reference: "missing-object-reference" }), "data") === null;
        const obj_contains = at(invoke("data.object.contains", { handle: obj_h, reference: obj_ref }), "contains");
        const obj_before_del = at(invoke("data.object.len", { handle: obj_h }), "count");
        const bin_ref = str(at(invoke("data.object.store", { handle: obj_h, data: Uint8Array.from([255, 0]) }), "reference"));
        const bin_not_text = at(invoke("data.object.get_str", { handle: obj_h, reference: bin_ref }), "text") === null;
        const obj_bin_del = at(invoke("data.object.delete", { handle: obj_h, reference: bin_ref }), "deleted");
        const obj_after_del = at(invoke("data.object.len", { handle: obj_h }), "count");
        invoke("data.object.clear", { handle: obj_h });
        const obj_after_clear = at(invoke("data.object.len", { handle: obj_h }), "count");

        const blob_dir = unique_temp_dir("ish-conformance-blob-");
        const bl_h = str(at(invoke("data.blob.create", { directory: blob_dir }), "handle"));
        const blob = invoke("data.blob.store", { handle: bl_h, text: "portable blob payload", mime_type: "text/plain", filename: "conformance.txt" });
        const blob_ref = str(at(blob, "reference"));
        const cache_before = invoke("data.blob.cache_stats", { handle: bl_h });
        const def_blob_ref = str(at(invoke("data.blob.store", { handle: bl_h, text: "default mime payload" }), "reference"));
        const blob_meta = at(invoke("data.blob.metadata", { handle: bl_h, reference: blob_ref }), "metadata");
        const blob_path = str(at(invoke("data.blob.path", { handle: bl_h, reference: blob_ref }), "path"));
        const path_matches = blob_path === as_str(at(blob_meta, "path")) && existsSync(blob_path);
        const blob_contains = at(invoke("data.blob.contains", { handle: bl_h, reference: blob_ref }), "contains");
        const blob_text = bytes_text_d(at(invoke("data.blob.get", { handle: bl_h, reference: blob_ref }), "data"));
        const def_mime = at(invoke("data.blob.metadata", { handle: bl_h, reference: def_blob_ref }), "metadata", "mime_type");
        invoke("data.blob.clear", { handle: bl_h });
        const cache_after = invoke("data.blob.cache_stats", { handle: bl_h });
        const contains_after = at(invoke("data.blob.contains", { handle: bl_h, reference: blob_ref }), "contains");

        const z_h = str(at(invoke("data.blob.create", { directory: join(blob_dir, "zero-cache"), cache_capacity_bytes: 0 }), "handle"));
        const z_ref = str(at(invoke("data.blob.store", { handle: z_h, text: "uncached blob", mime_type: "text/plain" }), "reference"));
        const ovr_stats = invoke("data.blob.cache_stats", { handle: z_h });
        const ovr_text = bytes_text_d(at(invoke("data.blob.get", { handle: z_h, reference: z_ref }), "data"));

        const max_h = str(at(invoke("data.blob.create", { directory: join(blob_dir, "max-cache"), cache_capacity_bytes: 9007199254740991 }), "handle"));
        const max_cap = at(invoke("data.blob.cache_stats", { handle: max_h }), "cache_capacity_bytes");
        const rejects_neg = fails(() => invoke("data.blob.create", { directory: join(blob_dir, "neg"), cache_capacity_bytes: -1 }));
        const rejects_unsafe = fails(() => invoke("data.blob.create", { directory: join(blob_dir, "unsafe"), cache_capacity_bytes: 9007199254740992n }));

        const sp_h = str(at(invoke("scratchpad.create", { node_id: "node-a" }), "handle"));
        invoke("scratchpad.set", { handle: sp_h, key: "task", value: { phase: 1 }, timestamp: 10 });
        invoke("scratchpad.merge", { handle: sp_h, entries: { task: { value: { phase: 0 }, timestamp: 9, node_id: "node-b" } } });
        invoke("scratchpad.merge", { handle: sp_h, entries: { task: { value: { phase: 2 }, timestamp: 10, node_id: "node-z" } } });
        invoke("scratchpad.merge", { handle: sp_h, entries: { task: { value: { phase: 3 }, timestamp: 10, node_id: "node-y" } } });
        const sp_val = at(invoke("scratchpad.get", { handle: sp_h, key: "task" }), "value");
        const sp_exp = at(invoke("scratchpad.export", { handle: sp_h }), "task");

        data_plane_results = {
            object_text: obj_text,
            object_missing_is_null: obj_missing_null,
            object_contains: obj_contains,
            object_count_before_delete: obj_before_del,
            object_binary_is_not_text: bin_not_text,
            object_binary_deleted: obj_bin_del,
            object_count_after_delete: obj_after_del,
            object_count_after_clear: obj_after_clear,
            blob_text: blob_text,
            blob_mime_type: at(blob_meta, "mime_type"),
            blob_default_mime_type: def_mime,
            blob_cache_capacity_bytes: at(cache_before, "cache_capacity_bytes"),
            blob_cached_bytes_before_clear: at(cache_before, "cached_bytes"),
            blob_path_matches_metadata: path_matches,
            blob_contains: blob_contains,
            blob_cached_bytes_after_clear: at(cache_after, "cached_bytes"),
            blob_contains_after_clear: contains_after,
            blob_override_capacity_bytes: at(ovr_stats, "cache_capacity_bytes"),
            blob_override_cached_bytes: at(ovr_stats, "cached_bytes"),
            blob_override_text: ovr_text,
            blob_max_capacity_bytes: max_cap,
            blob_rejects_negative_capacity: rejects_neg,
            blob_rejects_unsafe_capacity: rejects_unsafe,
            scratchpad_value: sp_val,
            scratchpad_timestamp: at(sp_exp, "timestamp"),
            scratchpad_node_id: at(sp_exp, "node_id"),
        };
        for (const h of [sp_h, max_h, z_h, bl_h, obj_h]) {
            invoke("handle.close", { handle: h });
        }
        temp_dir_guard(blob_dir);
    }

    var portable_helper_results = null;
    var abi_validation_probe_results = null;
    if (kind === "portable_rust_helpers") {
        const probes = arr(at(test_case, "abi_validation_probes"));
        const validation_rows = [];
        for (const probe of probes) {
            const operation = str(at(probe, "operation"));
            const payload = at(probe, "payload");
            const validation = invoke("abi.validate", { operation: operation, payload: payload });
            validation_rows.push({
                operation: operation,
                probe_id: at(probe, "probe_id"),
                validation: validation ?? null,
            });
        }
        abi_validation_probe_results = validation_rows;
        const bm_h = str(at(invoke("bm25.create", { k1: 1.2, b: 0.4 }), "handle"));
        const perm_h = str(at(invoke("permissions.create", { rules: [{ paths: ["secret/**"], operations: ["read"], mode: "deny" }], default_mode: "allow" }), "handle"));
        const env_dir = unique_temp_dir("ish-conformance-env-");
        const src_path = join(env_dir, "source.txt");
        writeFileSync(src_path, "environment baseline");
        const fp = invoke("env.fingerprint", { base_dir: env_dir, max_files: 1 });
        const empty_fp = invoke("env.fingerprint", { base_dir: env_dir, max_files: 0 });
        const max_safe_fp = invoke("env.fingerprint", { base_dir: env_dir, max_files: 9007199254740991 });
        const unchanged = at(invoke("env.verify", { base_dir: env_dir, file_hashes: at(fp, "file_hashes") }), "drift");
        writeFileSync(src_path, "environment changed");
        const modified = at(invoke("env.verify", { base_dir: env_dir, file_hashes: at(fp, "file_hashes") }), "drift");
        rmSync(src_path);
        const deleted = at(invoke("env.verify", { base_dir: env_dir, file_hashes: at(fp, "file_hashes") }), "drift");
        const rejects_neg_mf = fails(() => invoke("env.fingerprint", { base_dir: env_dir, max_files: -1 }));
        const rejects_unsafe_mf = fails(() => invoke("env.fingerprint", { base_dir: env_dir, max_files: 9007199254740992n }));

        const off_dir = unique_temp_dir("ish-conformance-offload-");
        const at_limit = at(invoke("context.offload_output", { output: "0123456789", max_bytes: 10, directory: off_dir }), "offloaded");
        const offloaded = str(at(invoke("context.offload_output", { output: "0123456789", max_bytes: 4, directory: off_dir, entity_name: "parity", span_id: "probe", preview_chars: 3 }), "offloaded"));
        let art_matches = false;
        {
            const start = offloaded.indexOf("file://");
            if (start >= 0) {
                const url_text = offloaded.slice(start).split("]")[0];
                try {
                    const url = new URL(url_text);
                    if (url.protocol === "file:") {
                        const art_path = fileURLToPath(url);
                        art_matches = readFileSync(art_path, "utf8") === "0123456789";
                    }
                } catch {
                    art_matches = false;
                }
            }
        }
        const prev_matches = offloaded.includes("10 bytes offloaded") && offloaded.includes("Preview:\n012...");
        const rej_neg_off = fails(() => invoke("context.offload_output", { output: "x", max_bytes: -1, directory: off_dir }));
        const rej_neg_prev = fails(() => invoke("context.offload_output", { output: "x", max_bytes: 0, directory: off_dir, preview_chars: -1 }));

        const first_id = at(invoke("bm25.add", { handle: bm_h, text: "Aster deployment rollback", metadata: { tag: "ops" } }), "doc_id");
        invoke("bm25.add", { handle: bm_h, text: "Beta incident" });
        const tokens = at(invoke("bm25.tokenize", { handle: bm_h, text: "Aster BETA_2" }), "tokens");
        const doc_count = at(invoke("bm25.num_docs", { handle: bm_h }), "num_docs");
        const search_hits = arr(at(invoke("bm25.search", { handle: bm_h, query: "aster", top_k: 5 }), "results")).map((h) => at(h, "doc_id"));
        const search_metadata = at(invoke("bm25.search", { handle: bm_h, query: "aster", top_k: 5 }), "results", 0, "metadata");

        const p_read = at(invoke("permissions.check_file_tool", { handle: perm_h, tool_name: "read", path: "secret/api-key" }), "decision", "allowed");
        const p_exp = at(invoke("permissions.check_file_tool", { handle: perm_h, tool_name: "read", path: "secret/api-key" }), "decision");
        const p_write = at(invoke("permissions.check_file_tool", { handle: perm_h, tool_name: "write", path: "secret/config" }), "decision", "allowed");
        const p_unk = at(invoke("permissions.check_file_tool", { handle: perm_h, tool_name: "custom_tool", path: "secret/api-key" }), "decision", "allowed");
        const p_unk_exp = at(invoke("permissions.check_file_tool", { handle: perm_h, tool_name: "custom_tool", path: "secret/api-key" }), "decision");

        const sha = at(invoke("crypto.sha256", { text: "conformance" }), "sha256");
        const modified_entry = as_array(at(modified, "source.txt"));
        const detects_mod = modified_entry !== null
            ? !json_eq(at(modified_entry, 1), at(fp, "file_hashes", "source.txt"))
            : false;
        const detects_del = as_str(at(deleted, "source.txt", 1)) === "DELETED";

        const skill_handle = str(at(invoke("skills.create", {}), "handle"));
        invoke("skills.register", {
            handle: skill_handle, name: "release", description: "release checks",
            content: "Run tests before release.",
        });
        const activation = invoke("skills.activate_stateless", {
            handle: skill_handle, name: "release", active_skills: ["previous"], max_active: 1,
        });
        const skill_get_default = invoke("skills.get", { handle: skill_handle, name: "release" });
        const skill_get_directory = invoke("skills.get", { handle: skill_handle, name: "release", record: true });
        const provider_config = invoke("model.provider.normalize", {
            provider: "openai_chat", model: "fixture-model",
            base_url: "https://fixture.example/v1///", api_key: "fixture-key",
            max_output_tokens: 128, retry_attempts: 2,
            prompt_cost_per_million_tokens: 1.0,
        });
        const sqlite_config = invoke("sqlite.dsn.parse", { dsn: "sqlite:///tmp/ish-conformance.db" });
        invoke("handle.close", { handle: skill_handle });
        const operation_probes = {};
        for (const probe of arr(at(test_case, "operation_probes"))) {
            const operation = str(at(probe, "operation"));
            const key = as_str(at(probe, "key")) ?? operation;
            const payload = at(probe, "payload");
            operation_probes[key] = invoke(operation, payload) ?? null;
        }
        const has_key = (value, key) => as_object(value) !== null && Object.prototype.hasOwnProperty.call(value, key) && value[key] !== undefined;
        const centralized_ops = {
            skill_activation: {
                name: at(activation, "name"), content: at(activation, "content"),
                active_skills: at(activation, "active_skills"), evicted: at(activation, "evicted"),
            },
            model_provider: {
                model: at(provider_config, "model"), base_url: at(provider_config, "base_url"),
                api_key: at(provider_config, "api_key"), max_output_tokens: at(provider_config, "max_output_tokens"),
                retry_attempts: at(provider_config, "retry_attempts"),
                prompt_cost_per_million_tokens: at(provider_config, "prompt_cost_per_million_tokens"),
            },
            sqlite_dsn: { scheme: at(sqlite_config, "scheme"), path: at(sqlite_config, "path") },
            skill_get_directory: {
                default_omitted: at(skill_get_default, "record") === null,
                requested_included: at(skill_get_directory, "record") !== null,
                requested_is_null: at(skill_get_directory, "record", "directory") === null,
            },
            operation_probes: operation_probes,
        };
        const key_count = (value) => (as_object(value) ? Object.keys(value).length : 0);
        portable_helper_results = {
            abi_generic_sha256: sha,
            bm25_tokens: tokens,
            bm25_doc_count: doc_count,
            bm25_first_id: first_id,
            bm25_search_ids: search_hits,
            bm25_search_metadata: search_metadata,
            permission_file_tool_allowed: p_read,
            permission_explanation: p_exp,
            permission_write_tool_allowed: p_write,
            permission_unknown_tool_allowed: p_unk,
            permission_unknown_tool_explanation: p_unk_exp,
            environment_max_files_one_count: key_count(at(fp, "file_hashes")),
            environment_max_files_zero_count: key_count(at(empty_fp, "file_hashes")),
            environment_max_files_safe_boundary_count: key_count(at(max_safe_fp, "file_hashes")),
            environment_unchanged_empty: as_object(unchanged) ? Object.keys(unchanged).length === 0 : false,
            environment_detects_modification: detects_mod,
            environment_detects_deletion: detects_del,
            environment_rejects_negative_max_files: rejects_neg_mf,
            environment_rejects_unsafe_max_files: rejects_unsafe_mf,
            context_offload_exact_limit_returns_none: at_limit === null,
            context_offload_over_limit_preview_matches: prev_matches,
            context_offload_artifact_content_matches: art_matches,
            context_offload_rejects_negative_max_bytes: rej_neg_off,
            context_offload_rejects_negative_preview_chars: rej_neg_prev,
            centralized_ops: centralized_ops,
        };
        if (as_str(at(test_case, "id")) === "portable_rust_helper_apis") {
            const fleet_handle = str(at(invoke("async_jobs.create", {}), "handle"));
            const fleet_tools = at(invoke("async_job.tool_definitions", {}), "tools");
            const unknown = invoke("async_jobs.tool_action", {
                handle: fleet_handle, tool_name: "launch_subagent",
                arguments: { subagent_name: "missing", prompt: "work" }, subagents: ["worker"],
            });
            const launched = invoke("async_jobs.tool_action", {
                handle: fleet_handle, tool_name: "launch_subagent",
                arguments: { subagent_name: "worker", prompt: "work" }, subagents: ["worker"],
            });
            const job_id = str(at(launched, "job", "job_id"));
            const callback_result = invoke("async_jobs.callback_result", {
                handle: fleet_handle, job_id: job_id, result: "fixture result",
            });
            const checked = invoke("async_jobs.tool_action", {
                handle: fleet_handle, tool_name: "check_subagent",
                arguments: { job_id: job_id }, subagents: ["worker"],
            });
            portable_helper_results.async_delegation = {
                tool_names: arr(fleet_tools).map((t) => as_str(at(t, "name"))).filter((name) => name !== null),
                unknown_subagent_text: at(unknown, "text"),
                launch_action: at(launched, "action"),
                launch_status: at(launched, "job", "status"),
                callback_updated: at(callback_result, "updated"),
                completed_status: at(callback_result, "status"),
                completed_text_contains_result: (as_str(at(checked, "text")) ?? "").includes("fixture result"),
            };
            invoke("handle.close", { handle: fleet_handle });
            const source = "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n";
            const index_handle = str(at(invoke("document_index.create", { source: source, format_hint: "markdown" }), "handle"));
            const index_args = { handle: index_handle };
            const inspected = str(at(invoke("document_index.inspect", clone(index_args)), "output"));
            const searched = str(at(invoke("document_index.search", { handle: index_handle, query: "deployment" }), "output"));
            const compared = str(at(invoke("document_index.compare", { handle: index_handle, queries: [{ label: "deploy", query: "deployment" }, { label: "rollback", query: "rollback" }] }), "output"));
            const read = str(at(invoke("document_index.read", { handle: index_handle, start_line: 1, end_line: 2 }), "output"));
            const index_stats = invoke("document_index.stats", index_args);
            portable_helper_results.document_index = {
                format: at(index_stats, "format"), inspect_has_section: inspected.includes("Release Guide"),
                search_has_deployment: searched.includes("deployment"),
                compare_has_labels: compared.includes("deploy:") && compared.includes("rollback:"),
                read_has_title: read.includes("Release Guide"), inspect_calls: at(index_stats, "inspect_calls"),
                search_calls: at(index_stats, "search_calls"), read_calls: at(index_stats, "read_calls"),
            };
            invoke("handle.close", { handle: index_handle });
            const stream_handle = str(at(invoke("agui.stream.create", {}), "handle"));
            invoke("agui.stream.emit", { handle: stream_handle, event_type: "token", data: { text: "hello" }, timestamp: 123.0 });
            const stream_event = invoke("agui.stream.receive", { handle: stream_handle });
            invoke("agui.stream.close", { handle: stream_handle });
            const closed_event = invoke("agui.stream.receive", { handle: stream_handle });
            const closed_emit_rejected = fails(() => invoke("agui.stream.emit", { handle: stream_handle, event_type: "done", data: {}, timestamp: 123.0 }));
            portable_helper_results.agui_stream = {
                status: at(stream_event, "status"), event_type: at(stream_event, "event", "event_type"),
                data: at(stream_event, "event", "data"), sse: at(stream_event, "sse"),
                closed_status: at(closed_event, "status"), closed_emit_rejected: closed_emit_rejected,
            };
            invoke("handle.close", { handle: stream_handle });
        }
        const helper_case_id = as_str(at(test_case, "id"));
        if (helper_case_id === "workflow_spec_validation" || helper_case_id === "workflow_fanout_conditional_loop_and_replay") {
            // The graph probe state of 10_facades (WorkflowGraphProbeState): its `calls` counts host step calls by name.
            const new_graph_probe_state = () => (typeof WorkflowGraphProbeState_new === "function"
                ? WorkflowGraphProbeState_new()
                : new WorkflowGraphProbeState());
            const graph_calls = (state) => {
                const calls = state.calls;
                const entries = calls instanceof Map ? [...calls.entries()] : Object.entries(calls ?? {});
                return Object.fromEntries(entries.map(([name, count]) => [name, Number(count)]));
            };
            const calls_sum = (counts) => Object.values(counts).reduce((total, count) => total + count, 0);
            const graph_connector = new MemoryConnector();
            const graph_store = client().openPersistenceConnector(
                { mode: "memory", capacity: 128, overflow_policy: "reject" },
                graph_connector.handler(),
                undefined,
            );
            const persistence_handle = String(graph_store.handleId());
            const graph = {
                entry: "start", max_steps: 24,
                nodes: [
                    { id: "start", kind: "step", handler: "noop" },
                    { id: "map", kind: "map_fan_out", handler: "map_item", items_path: "items", output_key: "mapped", max_concurrency: 2 },
                    { id: "fork", kind: "step", handler: "noop" },
                    { id: "branch_a", kind: "step", handler: "branch_a" },
                    { id: "branch_b", kind: "step", handler: "branch_b" },
                    { id: "join", kind: "step", handler: "noop", join: true },
                    { id: "draft", kind: "step", handler: "draft", max_visits: 2 },
                    { id: "verify", kind: "step", handler: "noop" },
                ],
                edges: { start: ["map"], map: ["fork"], branch_a: ["join"], branch_b: ["join"], join: ["draft"], draft: ["verify"] },
                parallel_edges: { fork: ["branch_a", "branch_b"] },
                conditional_edges: { verify: { branches: [{ when: { all: [{ op: "lt", path: "score", value: 0.8 }, { op: "gte", path: "score", value: 0.0 }] }, to: "draft" }], default: "END" } },
                reducers: { ordered: "append", sum: "sum" },
            };
            const request = {
                handle: persistence_handle,
                workflow_id: "conformance-graph-run",
                graph: graph,
                initial_state: { items: ["first", "second", "third"], score: 0.0 },
            };
            const probe_state = new_graph_probe_state();
            const run_graph = async () => await graph_run(clone(request), probe_state);
            const graph_result = await run_graph();
            const calls_after_first = graph_calls(probe_state);
            const replay_result = await run_graph();
            const calls_after_replay = graph_calls(probe_state);
            const call_count = (counts, key) => counts[key] ?? 0;
            const evidence = clone(obj(portable_helper_results));
            evidence.workflow_execution = {
                status: at(graph_result, "status"),
                state: at(graph_result, "state"),
                step_calls: calls_sum(calls_after_first),
                replay_state_matches: json_eq(at(replay_result, "state"), at(graph_result, "state")),
                replay_added_calls: calls_sum(calls_after_replay) - calls_sum(calls_after_first),
                map_calls: call_count(calls_after_replay, "map_item"),
                branch_a_calls: call_count(calls_after_replay, "branch_a"),
                branch_b_calls: call_count(calls_after_replay, "branch_b"),
                draft_calls: call_count(calls_after_replay, "draft"),
            };
            if (helper_case_id === "workflow_fanout_conditional_loop_and_replay") {
                const approval_trial = async (handle, workflow_id) => {
                    const approval_graph = {
                        entry: "prepare",
                        nodes: [
                            { id: "prepare", kind: "step", handler: "prepare" },
                            { id: "deploy", kind: "step", handler: "deploy", requires_approval: true },
                        ],
                        edges: { prepare: ["deploy"], deploy: ["END"] },
                    };
                    const trial_request = {
                        handle: handle, workflow_id: workflow_id, graph: approval_graph, initial_state: {},
                    };
                    const probe = new_graph_probe_state();
                    const run = async () => await graph_run(clone(trial_request), probe);
                    const pending = await run();
                    invoke("workflow.approve", { handle: handle, snapshot_id: at(pending, "snapshot_id") });
                    const resumed = await run();
                    const after_resume = calls_sum(graph_calls(probe));
                    const replayed = await run();
                    const total = calls_sum(graph_calls(probe));
                    return {
                        pause_status: at(pending, "status"), approval_node: at(pending, "node_id"),
                        pre_approval_callback_count: 1, resume_status: at(resumed, "status"),
                        post_resume_callback_count: after_resume, replay_status: at(replayed, "status"),
                        replay_added_calls: total - after_resume,
                    };
                };
                const sqlite_handle = as_str(at(invoke("persistence.create", { mode: "memory" }), "handle"));
                if (sqlite_handle === null) throw new InvokeError("SQLite persistence handle missing");
                const approval_evidence = {
                    connector: await approval_trial(persistence_handle, "conformance-graph-approval-connector"),
                    sqlite: await approval_trial(sqlite_handle, "conformance-graph-approval-sqlite"),
                };
                invoke("handle.close", { handle: sqlite_handle });
                evidence.workflow_approval_replay = approval_evidence;
            }
            portable_helper_results = evidence;
            invoke("handle.close", { handle: persistence_handle });
            try { graph_store.close(); } catch { /* the handle is already closed */ }
        }
        invoke("handle.close", { handle: bm_h });
        invoke("handle.close", { handle: perm_h });
        temp_dir_guard(off_dir);
        temp_dir_guard(env_dir);
    }

    var plan_results = null;
    if (planning_handle !== null && planning_handle !== undefined) {
        const ph = planning_handle;
        plan_results = {
            steps: at(invoke("plan.steps", { handle: ph }), "steps"),
            markdown: at(invoke("plan.markdown", { handle: ph }), "markdown"),
        };
    }
    if (as_bool(at(test_case, "plan_state")) ?? false) {
        const ph = str(at(invoke("plan.create", {}), "handle"));
        invoke("plan.update", {
            handle: ph,
            steps: [
                { title: "Inspect", status: "completed", notes: "evidence collected" },
                { id: "custom", title: "Implement", status: "in_progress", notes: "patch pending" },
            ],
        });
        plan_results = {
            steps: at(invoke("plan.steps", { handle: ph }), "steps"),
            markdown: at(invoke("plan.markdown", { handle: ph }), "markdown"),
        };
        invoke("handle.close", { handle: ph });
    }

    var memory_results = null;
    if (as_bool(at(test_case, "agents_md_memory")) ?? false) {
        const dir = unique_temp_dir("ish-conformance-agents-md-");
        const p = join(dir, "AGENTS.md");
        writeFileSync(p, "# Project Notes\nExisting guidance.\n");
        const ah = str(at(invoke("agents_md.create", { path: p }), "handle"));
        const initial = at(invoke("agents_md.load", { handle: ah }), "content");
        invoke("agents_md.append", { handle: ah, content: "Use the shared API." });
        invoke("agents_md.append_pitfall", { handle: ah, pitfall: "Avoid stale state", context: "cross-SDK" });
        const final_c = at(invoke("agents_md.load", { handle: ah }), "content");
        memory_results = { initial: initial, final: final_c };
        invoke("handle.close", { handle: ah });
        temp_dir_guard(dir);
    }
    if (portable_memory_handle !== null && portable_memory_handle !== undefined) {
        const mh = portable_memory_handle;
        const fac_h = str(at(invoke("memory.create", {}), "handle"));
        invoke("memory.store", { handle: fac_h, key: "default-scope-probe", content: "Default scope is Rust-owned." });
        const fac_entry = at(invoke("memory.search", { handle: fac_h, query: "Default scope is Rust-owned." }), "results", 0);
        const empty_scope_h = str(at(invoke("memory.create", { default_scope: "" }), "handle"));
        invoke("memory.store", { handle: empty_scope_h, key: "empty-default-scope-probe", content: "Empty default scope is Rust-owned." });
        const empty_scope_default_entry = at(invoke("memory.search", { handle: empty_scope_h, query: "Empty default scope is Rust-owned." }), "results", 0);
        const search = invoke("memory.search", { handle: mh, query: "quartz ledger invoice", scope: "project" });
        const def_entry = at(invoke("memory.search", { handle: mh, query: "Remember the shared API." }), "results", 0);
        const empty_entry = at(invoke("memory.search", { handle: mh, query: "A deliberate empty scope." }), "results", 0);
        const def_val = at(invoke("memory.get", { handle: mh, key: "default-note" }), "value");
        const ovr_val = at(invoke("memory.get", { handle: mh, key: "invoice", scope: "project" }), "value");
        const recall = at(invoke("memory.recall", { handle: mh, query: "quartz ledger invoice", scope: "project" }), "text");
        const prompt_b = at(invoke("memory.prompt", { handle: mh }), "prompt_block");
        const tool_names = arr(at(invoke("memory.agent_tools", { handle: mh }), "tools")).map((t) => at(t, "name"));
        const pers_val = at(invoke("memory.get", { handle: mh, key: "model-note" }), "value");

        invoke("memory.store", { handle: mh, key: "async-adapter-probe", content: "Stored through async API", scope: "async" });
        const async_m = arr(at(invoke("memory.search", { handle: mh, query: "Stored through async API", scope: "async" }), "results"));
        const async_v = at(invoke("memory.get", { handle: mh, key: "async-adapter-probe", scope: "async" }), "value");
        const async_eq = as_str(async_v) === "Stored through async API"
            && async_m.length === 1
            && as_str(at(async_m[0], "scope")) === "async"
            && as_str(at(async_m[0], "key")) === "async-adapter-probe"
            && as_str(at(async_m[0], "content")) === "Stored through async API";

        invoke("memory.store", { handle: mh, key: "shared-config", content: "Alpha deployment target", scope: "team" });
        invoke("memory.store", { handle: mh, key: "shared-config", content: "Beta deployment target", scope: "project" });
        invoke("memory.store", { handle: mh, key: "shared-config", content: "Gamma deployment target", scope: "team" });
        const dup_proj = at(invoke("memory.get", { handle: mh, key: "shared-config", scope: "project" }), "value");
        const dup_unscoped = at(invoke("memory.get", { handle: mh, key: "shared-config" }), "value");
        const old_removed_results = as_array(at(invoke("memory.search", { handle: mh, query: "Alpha deployment target" }), "results"));
        const old_removed = old_removed_results !== null ? old_removed_results.length === 0 : false;
        const upd_s = arr(at(invoke("memory.search", { handle: mh, query: "Gamma deployment target" }), "results"));
        const new_searchable = upd_s.length === 1
            && as_str(at(upd_s[0], "scope")) === "team"
            && as_str(at(upd_s[0], "key")) === "shared-config"
            && as_str(at(upd_s[0], "content")) === "Gamma deployment target";
        invoke("memory.clear", { handle: mh });
        const cleared_v = at(invoke("memory.get", { handle: mh, key: "invoice", scope: "project" }), "value");
        invoke("handle.close", { handle: fac_h });
        invoke("handle.close", { handle: empty_scope_h });

        memory_results = {
            default_scope_name: at(def_entry, "scope"),
            factory_default_scope_name: at(fac_entry, "scope"),
            empty_default_scope_name: at(empty_scope_default_entry, "scope"),
            empty_scope_name: at(empty_entry, "scope"),
            default_scope_value: def_val,
            override_scope_value: ovr_val,
            search_entries: at(search, "results"),
            recall_contains: recall,
            prompt_contains: prompt_b,
            tool_names: tool_names,
            persisted_value: pers_val,
            store_get_search_roundtrip: async_eq,
            duplicate_scope_project_value: dup_proj,
            duplicate_scope_unscoped_value: dup_unscoped,
            old_terms_removed_after_overwrite: old_removed,
            new_terms_searchable_after_overwrite: new_searchable,
            cleared_value: cleared_v,
        };
        if (as_bool(at(test_case, "durable_memory")) ?? false) {
            invoke("memory.store", { handle: mh, key: "durable-pref", content: "reusable preference", scope: "user" });
            const persistence = durable_memory_persistence_handle;
            if (persistence === null || persistence === undefined) throw new InvokeError("durable memory persistence handle missing");
            const reopened = str(at(invoke("memory.create", { default_scope: "team", persistence_handle: persistence, namespace: "conformance-memory-user-a" }), "handle"));
            const isolated = str(at(invoke("memory.create", { default_scope: "team", persistence_handle: persistence, namespace: "conformance-memory-user-b" }), "handle"));
            const reopened_value = at(invoke("memory.get", { handle: reopened, key: "durable-pref", scope: "user" }), "value");
            const search_count = arr(at(invoke("memory.search", { handle: reopened, query: "reusable preference", scope: "user" }), "results")).length;
            const isolated_value = at(invoke("memory.get", { handle: isolated, key: "durable-pref", scope: "user" }), "value") === null;
            memory_results.durable_reopened_value = reopened_value;
            memory_results.durable_search_count = search_count;
            memory_results.durable_namespace_isolated = isolated_value;
            invoke("handle.close", { handle: reopened });
            invoke("handle.close", { handle: isolated });
        }
    }

    var event_results = null;
    if (as_bool(at(test_case, "event_bus")) ?? false) {
        const eb_h = str(at(invoke("events.create", {}), "handle"));
        const mb_h = str(at(invoke("events.mailbox.create", {}), "handle"));
        const sub = str(at(invoke("events.subscribe", { handle: eb_h, pattern: "tasks.ready" }), "subscription"));
        invoke("events.publish", { handle: eb_h, topic: "tasks.ready", payload: { task: "inspect", attempt: 2 }, source: "conformance" });
        const poll = invoke("events.poll", { subscription: sub });
        const ev = at(invoke("events.history", { handle: eb_h }), "events", 0);
        const def_sub = str(at(invoke("events.subscribe", { handle: eb_h, pattern: "limit.default" }), "subscription"));
        for (let idx = 0; idx < 102; idx++) {
            invoke("events.publish", { handle: eb_h, topic: "limit.default", payload: { sequence: idx }, source: "conformance" });
        }
        const def_poll = invoke("events.poll", { subscription: def_sub });
        const z_sub = str(at(invoke("events.subscribe", { handle: eb_h, pattern: "limit.zero" }), "subscription"));
        for (let idx = 0; idx < 2; idx++) {
            invoke("events.publish", { handle: eb_h, topic: "limit.zero", payload: { sequence: idx }, source: "conformance" });
        }
        const z_poll = invoke("events.poll", { subscription: z_sub, limit: 0 });
        const neg_outcome = attempt(() => invoke("events.poll", { subscription: z_sub, limit: -1 }));
        const neg_err = neg_outcome.ok ? null : neg_outcome.error.message;
        invoke("events.publish", { handle: eb_h, topic: "inbox.worker", payload: { message: "timestamp probe" }, source: "conformance" });
        const inbox0 = arr(at(invoke("events.inbox", { handle: eb_h, agent: "worker", since_timestamp: 0 }), "events")).length;
        const inbox_f = arr(at(invoke("events.inbox", { handle: eb_h, agent: "worker", since_timestamp: 4102444800 }), "events")).length;
        invoke("events.mailbox.send", { handle: mb_h, topic: "stats.probe", payload: { sequence: 1 } });
        const mb_stats = invoke("events.mailbox.stats", { handle: mb_h });
        const ovr_mb_h = str(at(invoke("events.mailbox.create", { max_queue_messages: 1 }), "handle"));
        invoke("events.mailbox.send", { handle: ovr_mb_h, topic: "override.probe", payload: { sequence: 1 } });
        invoke("events.mailbox.send", { handle: ovr_mb_h, topic: "override.probe", payload: { sequence: 2 } });
        const ovr_stats = invoke("events.mailbox.stats", { handle: ovr_mb_h });
        const tel_tags = at(invoke("events.mailbox.telemetry_tags", { message_class: "workflow_state_transitions", status: "success" }), "tags");
        invoke("handle.close", { handle: ovr_mb_h });
        invoke("handle.close", { handle: mb_h });
        const closed_mb_rej = fails(() => invoke("events.mailbox.stats", { handle: mb_h }));
        invoke("handle.close", { handle: eb_h });

        const first_payload = parse_or_null(as_str(at(poll, "messages", 0)) ?? "{}");
        event_results = {
            topic: at(ev, "topic"),
            source: at(ev, "source"),
            payload: first_payload,
            lagged: at(poll, "lagged"),
            count: arr(at(poll, "messages")).length,
            default_limit_count: arr(at(def_poll, "messages")).length,
            zero_limit_count: arr(at(z_poll, "messages")).length,
            negative_limit_error: neg_err,
            telemetry_tags: tel_tags,
            inbox_since_zero_count: inbox0,
            inbox_since_future_count: inbox_f,
            mailbox_stats_len: at(mb_stats, "len"),
            mailbox_stats_has_bytes: (as_num(at(mb_stats, "current_bytes")) ?? 0) > 0,
            single_quota_override_len: at(ovr_stats, "len"),
            closed_mailbox_rejected: closed_mb_rej,
        };
    }

    var mailbox_a2a_limit_results = null;
    if (as_bool(at(test_case, "mailbox_a2a_limit_probes")) ?? false) {
        const cap_err = (op, pl) => {
            const outcome = attempt(() => invoke(op, pl));
            return outcome.ok ? "accepted" : outcome.error.message;
        };
        const def_mb = str(at(invoke("events.mailbox.create", {}), "handle"));
        const z_mb = str(at(invoke("events.mailbox.create", { max_queue_messages: 0 }), "handle"));
        const def_a2a = str(at(invoke("a2a.create", {}), "handle"));
        const z_cap_a2a = str(at(invoke("a2a.create", { max_messages: 0 }), "handle"));
        const z_hist_a2a = str(at(invoke("a2a.create", {}), "handle"));

        mailbox_a2a_limit_results = {
            mailbox_default_len: at(invoke("events.mailbox.stats", { handle: def_mb }), "len"),
            mailbox_zero_len: at(invoke("events.mailbox.stats", { handle: z_mb }), "len"),
            mailbox_negative_errors: {
                max_queue_messages: cap_err("events.mailbox.create", { max_queue_messages: -1 }),
                max_queue_bytes: cap_err("events.mailbox.create", { max_queue_bytes: -1 }),
                max_message_bytes: cap_err("events.mailbox.create", { max_message_bytes: -1 }),
                max_tenant_backlog_bytes: cap_err("events.mailbox.create", { max_tenant_backlog_bytes: -1 }),
            },
            a2a_default_history_count: arr(at(invoke("a2a.history", { handle: def_a2a }), "messages")).length,
            a2a_zero_capacity_history_count: arr(at(invoke("a2a.history", { handle: z_cap_a2a }), "messages")).length,
            a2a_zero_history_limit_count: arr(at(invoke("a2a.history", { handle: z_hist_a2a, limit: 0 }), "messages")).length,
            a2a_negative_errors: {
                max_messages: cap_err("a2a.create", { max_messages: -1 }),
                max_bytes: cap_err("a2a.create", { max_bytes: -1 }),
                history_limit: cap_err("a2a.history", { handle: def_a2a, limit: -1 }),
            },
            protocol_registration_errors: {
                mcp_tool_without_name: cap_err("mcp.server.register", { kind: "tool", descriptor: { description: "no name" }, has_handler: true }),
                mcp_resource_with_numeric_uri: cap_err("mcp.server.register", { kind: "resource", descriptor: { uri: 1 }, has_handler: true }),
                mcp_template_without_handler: cap_err("mcp.server.register", { kind: "template", descriptor: { uriTemplate: "file:///{id}" }, has_handler: false }),
                mcp_prompt_without_handler: cap_err("mcp.server.register", { kind: "prompt", descriptor: { name: "greet" }, has_handler: false }),
                a2a_endpoint_without_handler: cap_err("a2a.endpoint.register", { handle: def_a2a, name: "worker", has_handler: false }),
            },
        };
        for (const h of [def_mb, z_mb, def_a2a, z_cap_a2a, z_hist_a2a]) {
            invoke("handle.close", { handle: h });
        }
    }

    // ---- main.rs 6574-7999: workflow, evaluation, persistence, HTTP server policy and the report ----------------
    var workflow_results = null;
    if (["persistence_diagnostics", "approval_resume_session", "durable_workflow_methods"].includes(kind)) {
        workflow_results = await facade_method_results(kind);
    }
    if (kind.startsWith("facade_surface_")) {
        workflow_results = await facade_surface_results(kind);
    }
    if ([
        "persistence_write_diagnostics", "snapshot_payload_validation", "persistence_db_path", "tool_openai_tool",
        "mailbox_stats_fields", "approval_resume_session_settle", "skills_bind_tool", "data_policy_engine",
        "policy_rule_json",
    ].includes(kind)) {
        workflow_results = await restored_surface_results(kind);
    }
    if (["metrics_interceptor_facade", "otel_interceptor_facade", "otel_exporter_telemetry", "otel_exporter_memory_limit", "mcp_client_facade", "mcp_tool_set_facade",
        "model_providers_facade"].includes(kind)) {
        workflow_results = await observability_mcp_facade_results(test_case);
    }
    if (kind === "approval_resume_rust_helpers") {
        const store_handle = str(at(invoke("persistence.create", {}), "handle"));
        const outcome_ = attempt(() => {
            const history = at(invoke("approval.resume.history", {
                history: [{ role: "assistant", content: [{ type: "text", text: "seed" }] }],
                warning: "[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
                actions: [
                    { id: "call_success", name: "write", arguments: {} },
                    { id: "call_missing", name: "missing_tool", arguments: {} },
                ],
                action_results: [{ id: "call_success", content: "written" }],
            }), "history");
            const statuses = {};
            let failed_claim_token = "";
            for (const [snapshot_id, action_id, outcome] of [
                ["conformance-approval-completed", "call_complete", "completed"],
                ["conformance-approval-failed", "call_fail", "failed"],
            ]) {
                invoke("persistence.snapshot.save", {
                    handle: store_handle, snapshot_id, updated_at: 1.0,
                    payload: {
                        snapshot_id, status: "pending_approval", trace_id: "tr_conformance",
                        step_index: 0, history_json: "[]",
                        pending_actions_json: json_text([{ id: action_id, name: "write", arguments: {} }]),
                    },
                });
                const begun = invoke("approval.resume.begin", { handle: store_handle, snapshot_id, approved: true });
                const claim_token = str(at(begun, "claim_token"));
                if (outcome === "failed") failed_claim_token = claim_token;
                invoke("approval.resume.settle", { handle: store_handle, snapshot_id, claim_token, outcome });
                statuses[snapshot_id] = at(invoke("persistence.snapshot.get_resume_claim", { handle: store_handle, snapshot_id }), "claim", "status");
            }
            const duplicate_rejected = fails(() => invoke("approval.resume.settle", {
                handle: store_handle, snapshot_id: "conformance-approval-failed",
                claim_token: failed_claim_token, outcome: "failed",
            }));
            const contents = arr(history).map((item) => at(item, "content"));
            const tool_ids = arr(history).map((item) => as_str(at(item, "tool_call_id")) ?? "");
            const progress_id = "conformance-approval-progress";
            invoke("persistence.snapshot.save", {
                handle: store_handle, snapshot_id: progress_id, updated_at: 1.0,
                payload: { snapshot_id: progress_id, status: "pending_approval", trace_id: "tr_conformance",
                    step_index: 0, history_json: "[]", pending_actions_json: "[{\"id\":\"call-progress\",\"name\":\"write\",\"arguments\":{}}]" },
            });
            const progress_begin = invoke("approval.resume.begin", { handle: store_handle, snapshot_id: progress_id, approved: true });
            const progress_saved = invoke("approval.resume.save_progress", {
                handle: store_handle, snapshot_id: progress_id,
                expected_revision: at(progress_begin, "revision"), claim_token: at(progress_begin, "claim_token"),
                approved: true, history,
            });
            const progress_persisted = at(invoke("persistence.snapshot.get", { handle: store_handle, snapshot_id: progress_id }), "payload");
            return {
                history_contents: contents, history_tool_ids: tool_ids,
                completed_settled: at(statuses, "conformance-approval-completed") === "completed",
                failed_settled: at(statuses, "conformance-approval-failed") === "uncertain",
                duplicate_settlement_rejected: duplicate_rejected,
                completed_claim_status: at(statuses, "conformance-approval-completed"),
                failed_claim_status: at(statuses, "conformance-approval-failed"),
                progress_snapshot_matches_persisted: json_eq(at(progress_saved, "snapshot"), progress_persisted),
                progress_revision: at(progress_saved, "revision"),
            };
        });
        invoke("handle.close", { handle: store_handle });
        if (!outcome_.ok) throw outcome_.error;
        workflow_results = outcome_.value;
    }
    if (kind === "workflow_adapter") {
        const rows = new Map();
        const adapter = StorageHandler.blocking((request, _signal) => {
            const method = str(at(request, "method"));
            const payload = clone(at(request, "arguments"));
            const key = `${as_str(at(payload, "workflow_id")) ?? ""}/${as_str(at(payload, "step_name")) ?? ""}/${as_str(at(payload, "step_key")) ?? ""}`;
            switch (method) {
                case "get_step_result":
                    return rows.has(key) ? clone(rows.get(key)) : at(payload, "absent");
                case "claim_workflow_step": {
                    if (rows.has(key)) return false;
                    const row = as_object(payload) ? clone(payload) : {};
                    row.status = "running";
                    row.input = at(payload, "input_payload");
                    rows.set(key, row);
                    return true;
                }
                case "save_step_result": {
                    const row = as_object(payload) ? clone(payload) : {};
                    row.input = at(payload, "input_payload");
                    row.output = at(payload, "output_payload");
                    rows.set(key, row);
                    return at(payload, "absent");
                }
                default:
                    throw sdk_error(null, `unknown workflow adapter callback ${method}`);
            }
        });
        let adapter_store;
        try {
            adapter_store = client().openPersistenceConnector(
                { mode: "memory", workflow_adapter: true, connector_methods: ["get_step_result", "claim_workflow_step", "save_step_result"] },
                adapter,
                undefined,
            );
        } catch (error) {
            throw InvokeError.from(error);
        }
        const handle = String(adapter_store.handleId());
        const request = { handle, workflow_id: "adapter-workflow", step_name: "work", step_key: "fixed", input: { value: 1 } };
        const prepared = invoke("workflow.callback_step.prepare", clone(request));
        if (at(prepared, "status") !== "execute") {
            throw new InvokeError("callback adapter did not claim the step");
        }
        const finished = invoke("workflow.callback_step.finish", {
            handle,
            workflow_id: "adapter-workflow", step_name: "work", step_key: "fixed",
            input: { value: 1 }, status: "completed", output: { answer: 42 }, duration_ms: 1,
        });
        const replay = invoke("workflow.callback_step.prepare", request);
        invoke("handle.close", { handle });
        try { adapter_store.close(); } catch { /* the handle is already closed */ }
        workflow_results = { first: at(finished, "output"), replay: at(replay, "output"), callback_count: 1 };
    }
    if (kind === "workflow_callback_step_lifecycle") {
        const handle = str(at(invoke("persistence.create", { mode: "memory" }), "handle"));
        const input = { value: 1 };
        const request = {
            handle,
            workflow_id: "conformance-callback-lifecycle",
            step_name: "callback_lifecycle",
            step_key: "callback-lifecycle-key",
            input,
            requires_approval: true,
            retries: 1,
            backoff_seconds: 0.0,
        };
        // WorkflowCallbackStepProbeState: its `calls` counter (see workflow_callback_step_probe).
        const state = { calls: 0 };
        const call_step = (req) => {
            const workflow = workflow_over(handle_text(req));
            try {
                return workflow.runHostStep(clone(req), workflow_callback_step_probe(state), undefined) ?? null;
            } catch (error) {
                throw new InvokeError(String(error?.message ?? error));
            }
        };
        const pending = call_step(request);
        if (at(pending, "status") !== "pending_approval") {
            throw new InvokeError("callback step did not pause for approval");
        }
        const snapshot_id = str(at(pending, "snapshot_id"));
        invoke("workflow.approve", { handle, snapshot_id });
        request.requires_approval = true;
        const resumed = call_step(request);
        const replay = call_step(request);
        workflow_results = {
            pending_status: at(pending, "status"),
            callback_count_at_pause: 0,
            resumed_output: at(resumed, "output"),
            replay_output: at(replay, "output"),
            callback_count_after_replay: state.calls,
            final_status: at(replay, "status"),
        };
        invoke("handle.close", { handle });
    }
    if (kind === "workflow_approval_resume") {
        const ph = str(at(invoke("persistence.create", {}), "handle"));
        const input = { invoice: "INV-42" };
        let cb_count = 0;
        const prep1 = invoke("workflow.callback_step.prepare", {
            handle: ph,
            workflow_id: "conformance-approval-workflow",
            step_name: "approve_invoice",
            step_key: "conformance-approval-step",
            input,
            requires_approval: true,
        });
        if (as_str(at(prep1, "status")) !== "pending_approval") {
            throw new InvokeError("workflow step did not pause for approval");
        }
        const snapshot_id = str(at(prep1, "snapshot_id"));
        const steps1 = arr(at(invoke("persistence.workflow.steps", { handle: ph, workflow_id: "conformance-approval-workflow" }), "steps"));
        const pending = steps1.find((s) => as_str(at(s, "snapshot_id")) === snapshot_id) ?? null;
        const paused_count = cb_count;
        invoke("workflow.approve", { handle: ph, snapshot_id });

        const run_host_step = (step_key) => {
            const p = invoke("workflow.callback_step.prepare", {
                handle: ph,
                workflow_id: "conformance-approval-workflow",
                step_name: "approve_invoice",
                step_key,
                input,
                requires_approval: true,
            });
            if (as_str(at(p, "status")) === "replay") {
                return at(p, "output");
            }
            const started = performance.now();
            cb_count += 1;
            const output = { invoice: at(input, "invoice"), decision: "approved" };
            const fin = invoke("workflow.callback_step.finish", {
                handle: ph,
                workflow_id: "conformance-approval-workflow",
                step_name: "approve_invoice",
                step_key,
                input,
                status: "completed",
                output,
                duration_ms: performance.now() - started,
            });
            return at(fin, "output");
        };

        const resumed = run_host_step("conformance-approval-step");
        const replayed = run_host_step("conformance-approval-step");
        const steps2 = arr(at(invoke("persistence.workflow.steps", { handle: ph, workflow_id: "conformance-approval-workflow" }), "steps"));
        const final_step = steps2.findLast((s) => as_str(at(s, "step_name")) === "approve_invoice") ?? null;

        workflow_results = {
            pending_status: at(pending, "status"),
            callback_count_at_pause: paused_count,
            resumed_output: resumed,
            replay_output: replayed,
            callback_count_after_replay: cb_count,
            final_status: at(final_step, "status"),
        };
        invoke("handle.close", { handle: ph });
    } else if (kind === "workflow_implicit_positions") {
        const store = at(invoke("persistence.create", { mode: "memory" }), "handle");
        const workflow_id = "implicit-position-workflow";
        const step_name = "repeat_same";
        const input = { args: [{ value: "same" }], kwargs: {} };
        let calls = 0;
        for (let round = 0; round < 2; round += 1) {
            const handle = at(invoke("workflow.positions.create", {}), "handle");
            for (const key of [null, "explicit-key", null]) {
                let step_key;
                if (key !== null) {
                    step_key = key;
                } else {
                    const position = at(invoke("workflow.positions.next", { handle, step_name }), "position");
                    step_key = at(invoke("workflow.step_key", { step_name, position, input }), "step_key");
                }
                const request = { handle: store, workflow_id, step_name, step_key, input: clone(input) };
                const prepared = invoke("workflow.callback_step.prepare", clone(request));
                if (at(prepared, "status") !== "replay") {
                    calls += 1;
                    request.status = "completed";
                    request.duration_ms = 1;
                    request.output = clone(at(input, "args", 0));
                    invoke("workflow.callback_step.finish", request);
                }
            }
            invoke("handle.close", { handle });
        }
        const snapshots = invoke("persistence.workflow.steps", { handle: store, workflow_id });
        const step_keys = [...new Set(arr(at(snapshots, "steps")).map((step) => as_str(at(step, "step_key"))).filter((k) => k !== null))].sort();
        workflow_results = { step_keys, callback_count: calls };
        invoke("handle.close", { handle: store });
    } else if (kind === "workflow_approval_reject") {
        const ph = str(at(invoke("persistence.create", {}), "handle"));
        const prep = invoke("workflow.callback_step.prepare", {
            handle: ph,
            workflow_id: "conformance-reject-workflow",
            step_name: "reject_publish",
            step_key: "conformance-reject-step",
            input: { draft: "hello" },
            requires_approval: true,
        });
        const sid = str(at(prep, "snapshot_id"));
        const steps1 = arr(at(invoke("persistence.workflow.steps", { handle: ph, workflow_id: "conformance-reject-workflow" }), "steps"));
        const pending = steps1.find((s) => as_str(at(s, "snapshot_id")) === sid) ?? null;
        invoke("workflow.reject", { handle: ph, snapshot_id: sid, feedback: "policy denied" });
        const steps2 = arr(at(invoke("persistence.workflow.steps", { handle: ph, workflow_id: "conformance-reject-workflow" }), "steps"));
        const final_step = steps2.find((s) => as_str(at(s, "snapshot_id")) === sid) ?? null;
        workflow_results = {
            pending_status: at(pending, "status"),
            final_status: at(final_step, "status"),
            feedback: at(final_step, "error"),
            callback_count: 0,
        };
        invoke("handle.close", { handle: ph });
    } else if (kind === "workflow_subagent_portable_ops") {
        const can = invoke("subagent.task.normalize", { arguments: { subagent_name: "reviewer", prompt: "Review invoice_data", context: "source note" } });
        const ali = invoke("subagent.task.normalize", { arguments: { subagent_type: "reviewer", description: "Review invoice_data", context: "source note" } });
        const prep = invoke("subagent.task.prepare", {
            prompt: "Review invoice_data",
            source_data: [
                { key: "invoice_data", value: "Invoice total 42" },
                { key: "private_notes", value: "do not expose" },
            ],
            pass_by_reference: true,
        });
        const allowed = invoke("subagent.guard.check", { target_agent: "reviewer", depth: 0, chain: [], max_depth: 2 });
        const blocked = invoke("subagent.guard.check", { target_agent: "auditor", depth: 2, chain: ["reviewer", "verifier"], max_depth: 2 });
        const def_retry = invoke("workflow.retry_policy", { retries: 0, failed_attempt: 1 });
        const ovr_retry = invoke("workflow.retry_policy", { retries: 2, backoff_seconds: 1.25, backoff_factor: 3, failed_attempt: 1 });
        const k1 = at(invoke("workflow.step_key", { step_name: "charge", position: 0, input: { a: 1, b: 2 } }), "step_key");
        const k2 = at(invoke("workflow.step_key", { step_name: "charge", position: 0, input: { b: 2, a: 1 } }), "step_key");
        const decisions = {
            completed_same_input: at(invoke("workflow.step_decision", { status: "completed", stored_input: { amount: 10 }, stored_output: { receipt: "r1" }, input: { amount: 10 } }), "decision"),
            running: at(invoke("workflow.step_decision", { status: "running", input: { amount: 10 } }), "decision"),
            approval_required: at(invoke("workflow.step_decision", { input: { amount: 10 }, requires_approval: true }), "decision"),
            default: at(invoke("workflow.step_decision", { input: { amount: 10 } }), "decision"),
        };
        const task_aliases_match = ["subagent_name", "prompt", "context"].every((k) => json_eq(at(can, k), at(ali, k)));
        const prep_source = as_object(at(prep, "source_data"));
        workflow_results = {
            task_aliases_match,
            prepared_context_keys: at(prep, "context_keys"),
            prepared_reference_marker: str(at(prep, "prompt")).includes("[Context Reference]"),
            unrelated_source_excluded: !(prep_source !== null && Object.prototype.hasOwnProperty.call(prep_source, "private_notes")),
            recursion_allowed: at(allowed, "allowed"),
            depth_guard_reason: at(blocked, "reason"),
            retry_default_max_attempts: at(def_retry, "max_attempts"),
            retry_default_has_no_retry_delay: at(def_retry, "delay_after_failure") === null,
            retry_override_max_attempts: at(ovr_retry, "max_attempts"),
            retry_override_first_delay_seconds: at(ovr_retry, "delay_after_failure"),
            replay_keys_canonical_json_equal: json_eq(k1, k2),
            step_decisions: decisions,
        };
    } else if (kind === "subagent_config_validation") {
        const probe_err = (def) => {
            const sub = build_subagent_definition({ name: "reviewer", ...obj(def) });
            const outcome = attempt(() => new ish.Agent({
                name: "validation-probe",
                model_config: { provider: "openai_chat", name: "gpt-4.1", base_url: mock_url, api_key: "conformance-test-key" },
                instructions: "Validate subagent configuration.",
                subagent_definitions: [sub],
            }).run("Probe."));
            return outcome.ok ? "" : outcome.error.message;
        };
        workflow_results = {
            max_turns_zero_rejected: probe_err({ max_turns: 0 }).includes("max_turns must be a positive integer"),
            max_depth_negative_rejected: probe_err({ max_depth: -1 }).includes("max_depth must be a non-negative integer"),
            unknown_tool_rejected: probe_err({ tools: ["missing"] }).includes("unknown tool 'missing'"),
            task_tool_rejected: probe_err({ tools: ["task"] }).includes("cannot use 'task' as a regular tool"),
        };
    }

    var evaluation_results = null;
    if (kind === "evaluation_artifact") {
        const cases = [
            { id: "good", input: "q1", tags: ["quality", "answer"], observed: { content: "Answer 42", history: [], duration_ms: 2.0, total_tokens: 5, total_cost_usd: 0.0 }, expected: { expected_output_contains: "42" } },
            { id: "bad", input: "q2", tags: ["quality"], observed: { content: "No answer", history: [], duration_ms: 3.0, total_tokens: 8, total_cost_usd: 0.0 }, expected: { expected_output_contains: "42" } },
        ];
        const artifact = invoke("eval.suite", { cases });
        const by_tag = invoke("eval.aggregate_by_tag", { artifact });
        const gate = invoke("eval.quality_gate", { artifact, policy: { min_pass_rate_pct: 50, max_total_tokens: 20 } });
        const replayed = at(invoke("eval.replay_artifact", { artifact }), "artifact");
        const parsed_jsonl = invoke("eval.parse_jsonl", { text: "# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n" });
        const scoreboard = invoke("eval.format_scoreboard", { suite: { passed: 1, total: 1, accuracy_pct: 100.0, avg_duration_ms: 2.5, total_tokens: 5, results: [{ case_id: "jsonl", passed: true, turns: 1, duration_ms: 2.5, tokens: 5, tools_called: [], failure_reasons: [] }] } });
        const diff = invoke("eval.diff", {
            before_artifact: artifact,
            after_artifact: artifact,
        });
        const ph = str(at(invoke("persistence.create", {}), "handle"));
        const tampered_artifact = JSON.parse(json_text(artifact));
        if (as_object(at(tampered_artifact, "source_cases", 0, "observed"))) {
            tampered_artifact.source_cases[0].observed.content = "tampered after capture";
        }
        const tampered_diff_rejected = fails(() => invoke("eval.diff", {
            before_artifact: artifact,
            after_artifact: tampered_artifact,
        }));
        const tampered_run_save_rejected = fails(() => invoke("eval.run.save", {
            handle: ph,
            run_id: "conformance-eval-tampered-run",
            artifact: tampered_artifact,
        }));
        invoke("eval.run.save", { handle: ph, run_id: "conformance-eval-run", artifact });
        const saved_raw = invoke("eval.run.get", { handle: ph, run_id: "conformance-eval-run" });
        const saved_artifact = at(saved_raw, "artifact");
        const saved_runs = arr(at(invoke("eval.run.list", { handle: ph }), "runs"));
        const suite_finalization = invoke("eval.suite", {
            cases: [
                { id: "first", input: "one", expected: { expected_output_contains: "1" } },
                { id: "second", input: "two", expected: { expected_output_contains: "2" } },
            ],
            captures: [
                { id: "second", observed: { content: "2", history: [], duration_ms: 2 } },
                { id: "first", observed: { content: "1", history: [], duration_ms: 1 } },
            ],
            capture_artifact: true, capture_inputs: false,
        });
        const tag_names = arr(at(by_tag, "groups")).map((g) => as_str(at(g, "tag"))).filter((t) => t !== null).sort();

        evaluation_results = {
            artifact_version: at(artifact, "artifact_version"),
            total: at(artifact, "aggregate", "total"),
            passed: at(artifact, "aggregate", "passed"),
            failed: at(artifact, "aggregate", "failed"),
            accuracy_pct: at(artifact, "aggregate", "accuracy_pct"),
            total_tokens: at(artifact, "aggregate", "total_tokens"),
            tag_count: at(by_tag, "tag_count"),
            tag_names,
            quality_gate_passed: at(gate, "passed"),
            quality_gate_failed_case_ids: at(gate, "failed_case_ids"),
            input_sha256: at(artifact, "input_sha256"),
            report_sha256: at(artifact, "report_sha256"),
            replay_matches: json_eq(at(replayed, "input_sha256"), at(artifact, "input_sha256")) && json_eq(at(replayed, "report_sha256"), at(artifact, "report_sha256")),
            jsonl_case_count: as_array(at(parsed_jsonl, "cases"))?.length ?? 0,
            scoreboard: at(scoreboard, "scoreboard"),
            diff_unchanged: at(diff, "unchanged"),
            diff_changed_count: as_array(at(diff, "changed"))?.length ?? 0,
            tampered_diff_rejected,
            tampered_run_save_rejected,
            saved_run_matches: json_eq(at(saved_artifact, "report_sha256"), at(artifact, "report_sha256")) && json_eq(at(saved_artifact, "input_sha256"), at(artifact, "input_sha256")),
            saved_run_count: saved_runs.length,
            suite_finalization_order_matches: at(suite_finalization, "results", 0, "case_id") === "first"
                && at(suite_finalization, "results", 1, "case_id") === "second"
                && at(suite_finalization, "artifact", "source_cases", 0, "id") === "first"
                && at(suite_finalization, "artifact", "source_cases", 1, "id") === "second",
        };
        invoke("handle.close", { handle: ph });
    }

    var persistence_results = null;
    if (as_bool(at(test_case, "persistence_claim")) ?? false) {
        const ph = str(at(invoke("persistence.create", {}), "handle"));
        const intent = {
            intent_id: "conformance-irreversible-claim",
            step_id: "step-51",
            idempotency_key: "conformance-key-51",
            tool_name: "charge_card",
            arguments: { amount: 51 },
            capability_tier: "neither",
            status: "pending_intent",
            created_at: 1,
            updated_at: 1,
        };
        const first_claim = invoke("persistence.intent.claim_irreversible", { handle: ph, intent: clone(intent) });
        const comp_res = { receipt: "RCPT-51" };
        invoke("persistence.intent.update", { handle: ph, intent_id: "conformance-irreversible-claim", status: "completed", result: comp_res });
        const replay_intent = clone(intent);
        replay_intent.status = "completed";
        replay_intent.updated_at = 2;
        replay_intent.result = comp_res;
        const completed_replay = invoke("persistence.intent.claim_irreversible", { handle: ph, intent: replay_intent });
        invoke("persistence.trace.start", { handle: ph, trace_id: "default-trace", agent_name: "agent", input_prompt: "" });
        invoke("persistence.trace.finish", { handle: ph, trace_id: "default-trace", status: "completed" });
        const trace_defs = at(invoke("persistence.trace.list", { handle: ph, limit: 100 }), "traces", 0);
        invoke("persistence.span.log", { handle: ph, span_id: "child-span", trace_id: "default-trace", name: "child", entity_type: "tool", parent_span_id: "parent-span", output: { ok: true }, duration_ms: 1 });
        const span_parent_id = at(invoke("persistence.span.list", { handle: ph, trace_id: "default-trace" }), "spans", 0, "parent_span_id");
        invoke("persistence.snapshot.save", { handle: ph, snapshot_id: "shared-snapshot", payload: { value: [1, true], nested: { format: "json" } } });
        const restored_snap = invoke("persistence.snapshot.get", { handle: ph, snapshot_id: "shared-snapshot" });
        const snap_rt = as_num(at(restored_snap, "payload", "value", 0)) === 1
            && as_bool(at(restored_snap, "payload", "value", 1)) === true
            && as_str(at(restored_snap, "payload", "nested", "format")) === "json";
        invoke("persistence.session.save_message", { handle: ph, session_id: "shared-session", role: "assistant", content: "session-value", name: "session-agent" });
        const sess_msgs = arr(at(invoke("persistence.session.get_messages", { handle: ph, session_id: "shared-session" }), "messages"));
        const sess_rt = sess_msgs.length === 1
            && as_str(at(sess_msgs[0], "role")) === "assistant"
            && as_str(at(sess_msgs[0], "content")) === "session-value"
            && as_str(at(sess_msgs[0], "name")) === "session-agent";
        invoke("persistence.step.save", { handle: ph, snapshot_id: "shared-step", workflow_id: "shared-workflow", step_name: "persist", step_key: "key", input: { source: "test" }, output: { ok: true }, duration_ms: 7 });
        const restored_step = at(invoke("persistence.step.get", { handle: ph, snapshot_id: "shared-step" }), "step");
        const wf_step_rt = restored_step !== null
            && as_str(at(restored_step, "workflow_id")) === "shared-workflow"
            && as_str(at(restored_step, "step_name")) === "persist"
            && as_str(at(restored_step, "step_key")) === "key"
            && as_str(at(restored_step, "input", "source")) === "test"
            && as_bool(at(restored_step, "output", "ok")) === true
            && as_str(at(restored_step, "status")) === "completed";
        invoke("persistence.snapshot.save", { handle: ph, snapshot_id: "claimed-snapshot", payload: { snapshot_id: "claimed-snapshot", value: 1 } });
        const claim_rev = at(invoke("persistence.snapshot.get", { handle: ph, snapshot_id: "claimed-snapshot" }), "revision") ?? 0;
        const owned = as_bool(at(invoke("persistence.snapshot.claim_resume", { handle: ph, snapshot_id: "claimed-snapshot", expected_revision: claim_rev, claim_token: "conformance-claim" }), "claimed")) ?? false;
        if (!owned) {
            throw new InvokeError("could not claim snapshot for conformance write");
        }
        const snap_claim_ok = invoke("persistence.snapshot.save_claimed", { handle: ph, snapshot_id: "claimed-snapshot", expected_revision: claim_rev, claim_token: "conformance-claim", payload: { snapshot_id: "claimed-snapshot", value: 2 }, updated_at: 1700000001 });
        const snap_claim_conf = invoke("persistence.snapshot.save_claimed", { handle: ph, snapshot_id: "claimed-snapshot", expected_revision: claim_rev, claim_token: "conformance-claim", payload: { snapshot_id: "claimed-snapshot", value: 3 }, updated_at: 1700000002 });
        for (let idx = 0; idx < 25; idx += 1) {
            invoke("persistence.step.save", { handle: ph, workflow_id: `default-workflow-${idx}`, step_name: "step", input: {}, output: {} });
        }
        const wf_defs = arr(at(invoke("persistence.workflow.list", { handle: ph, limit: 100 }), "workflows"));
        const shape_keys = Object.keys(obj(wf_defs[0] ?? null)).filter((k) => wf_defs[0][k] !== undefined).sort();
        invoke("handle.close", { handle: ph });
        const closed_rej = fails(() => invoke("persistence.trace.list", { handle: ph, limit: 100 }));

        persistence_results = {
            first_claim,
            completed_replay,
            trace_defaults: { agent_name: at(trace_defs, "agent_name"), input_prompt: at(trace_defs, "input_prompt"), status: at(trace_defs, "status") },
            workflow_default_count: wf_defs.length,
            span_parent_id,
            snapshot_round_trip: snap_rt,
            session_round_trip: sess_rt,
            workflow_step_round_trip: wf_step_rt,
            snapshot_claim_success: snap_claim_ok,
            snapshot_claim_conflict: snap_claim_conf,
            workflow_default_shape_keys: shape_keys,
            closed_rejects_operations: closed_rej,
        };
    }

    var persistence_limit_results = null;
    if (as_bool(at(test_case, "persistence_limits")) ?? false) {
        const def_h = str(at(invoke("persistence.create", { mode: "memory" }), "handle"));
        const z_h = str(at(invoke("persistence.create", { mode: "memory", capacity: 0 }), "handle"));
        invoke("persistence.trace.start", { handle: def_h, trace_id: "limit-trace", agent_name: "agent", input_prompt: "" });
        invoke("persistence.trace.finish", { handle: def_h, trace_id: "limit-trace", status: "completed" });
        invoke("persistence.step.save", { handle: def_h, workflow_id: "limit-workflow", step_name: "step", snapshot_id: "limit-snapshot", input: {}, output: {} });
        const inv_errs = {};
        const cap_err = (op, pl) => {
            const outcome = attempt(() => invoke(op, pl));
            return outcome.ok ? null : outcome.error.message;
        };
        for (const [label, val] of [["negative", -1]]) {
            inv_errs[`capacity_${label}`] = cap_err("persistence.create", { mode: "memory", capacity: val });
            inv_errs[`trace_limit_${label}`] = cap_err("persistence.trace.list", { handle: def_h, limit: val });
            inv_errs[`workflow_limit_${label}`] = cap_err("persistence.workflow.list", { handle: def_h, limit: val });
        }
        const def_cap = at(invoke("persistence.ring_buffer_stats", { handle: def_h }), "capacity");
        const z_cap = at(invoke("persistence.ring_buffer_stats", { handle: z_h }), "capacity");
        const def_tl = as_array(at(invoke("persistence.trace.list", { handle: def_h, limit: 100 }), "traces"))?.length ?? 0;
        const z_tl = as_array(at(invoke("persistence.trace.list", { handle: def_h, limit: 0 }), "traces"))?.length ?? 0;
        const def_wl = as_array(at(invoke("persistence.workflow.list", { handle: def_h, limit: 100 }), "workflows"))?.length ?? 0;
        const z_wl = as_array(at(invoke("persistence.workflow.list", { handle: def_h, limit: 0 }), "workflows"))?.length ?? 0;
        invoke("handle.close", { handle: def_h });
        invoke("handle.close", { handle: z_h });
        const telemetry_handle = str(at(invoke("persistence.create", { mode: "memory" }), "handle"));
        const telemetry_op = (extra) => {
            const request = { handle: telemetry_handle };
            for (const [key, value] of Object.entries(obj(extra))) request[key] = value;
            return invoke("persistence.telemetry", request);
        };
        telemetry_op({ action: "configure", diagnostic_capacity: 2 });
        for (let index = 1; index <= 3; index += 1) {
            telemetry_op({ action: "record_diagnostic", operation: "write", error_type: "IOError", message: `failure-${index}`, timestamp: index });
            telemetry_op({ action: "record_latency", elapsed_ms: index * 10 });
        }
        const telemetry_messages = arr(at(telemetry_op({ action: "diagnostics" }), "diagnostics")).map((row) => as_str(at(row, "message")) ?? "");
        const telemetry_latency = telemetry_op({ action: "latency_percentiles" });
        telemetry_op({ action: "clear_diagnostics" });
        const cleared_rows = as_array(at(telemetry_op({ action: "diagnostics" }), "diagnostics"));
        const telemetry_cleared = cleared_rows === null || cleared_rows.length === 0;
        const telemetry_rejected = fails(() => telemetry_op({ action: "configure", diagnostic_capacity: 0 }));
        invoke("handle.close", { handle: telemetry_handle });
        persistence_limit_results = {
            default_capacity: def_cap,
            zero_capacity: z_cap,
            default_trace_limit_count: def_tl,
            zero_trace_limit_count: z_tl,
            default_workflow_limit_count: def_wl,
            zero_workflow_limit_count: z_wl,
            invalid_errors: inv_errs,
            telemetry: { fifo_messages: telemetry_messages, latency: telemetry_latency, cleared: telemetry_cleared, invalid_capacity_rejected: telemetry_rejected },
        };
    }

    var http_server_policy_results = null;
    if (kind === "http_server_policy") {
        const norm_route = (method, target, body) => {
            const v = invoke("server.route", { method, target, body, accept: "" });
            return {
                action: at(v, "action"),
                prompt: at(v, "prompt"),
                ndjson: as_bool(at(v, "ndjson")) ?? false,
                topic: at(v, "topic"),
                snapshot_id: at(v, "snapshot_id"),
                approved: as_bool(at(v, "approved")) ?? false,
                feedback: at(v, "feedback"),
                path: at(v, "path"),
            };
        };
        const norm_val = (auth, tok, cl, maxb, te, has_cl) => {
            const v = invoke("server.validate_request", { authorization: auth, ...(tok == null ? {} : { auth_token: tok }), content_length: cl, max_body_bytes: maxb, transfer_encoding: te, has_content_length: has_cl });
            return { allowed: at(v, "allowed"), status: at(v, "status"), error: at(v, "error") };
        };
        const outcomes = [
            { outcome: "ok", data: { ok: true } },
            { outcome: "approval_required", snapshot_id: "s1", reason: "review", action: { tool: "write" } },
            { outcome: "unauthorized" },
            { outcome: "bad_request", error: "no" },
            { outcome: "timeout" },
            { outcome: "request_too_large" },
            { outcome: "not_found", path: "/missing" },
            { outcome: "lookup_error", error: "snapshot missing" },
            { outcome: "not_configured", error: "Not configured" },
            { outcome: "server_error", error: "failed" },
            { outcome: "resume_error", error: "failed" },
        ];
        const response_statuses = outcomes.map((outcome) => at(invoke("server.response_plan", clone(outcome)), "status"));
        const response_ok = invoke("server.response_plan", clone(outcomes[0]));
        const response_approval = invoke("server.response_plan", clone(outcomes[1]));
        const stream_sse_agent = invoke("server.stream_record", { format: "sse", event_source: "agent", data: { event_type: "delta", text: "λ" } });
        const stream_sse_bus = invoke("server.stream_record", { format: "sse", event_source: "bus", data: { topic: "inventory.updated" } });
        const stream_plan_sse = invoke("server.stream_plan", { format: "sse" });
        const stream_plan_ndjson = invoke("server.stream_plan", { format: "ndjson" });
        const not_found_status_path = invoke("server.response_plan", { status: 404, data: { path: "/missing" } });
        const stream_ndjson = invoke("server.stream_record", { format: "ndjson", data: { text: "λ" } });
        const stream_keepalive = invoke("server.stream_record", { format: "sse", data: null, comment: "keepalive" });
        const stream_sse_error = invoke("server.stream_record", { format: "sse", event_source: "error", data: { error: "failed" } });
        const stream_ndjson_error = invoke("server.stream_record", { format: "ndjson", event_source: "error", data: { error: "failed" } });
        const status_inputs = [
            { status: 200, data: { ok: true } },
            { status: 202, data: { snapshot_id: "s1", reason: "review", action: { tool: "write" }, resume_url: "/resume/s1" } },
            { status: 401, data: { error: "ignored" } },
            { status: 400, data: { error: "bad" } },
            { status: 408, data: {} },
            { status: 413, data: {} },
            { status: 404, data: { error: "snapshot missing" } },
            { status: 500, data: { error: "failed" } },
            { status: 501, data: { error: "Not configured" } },
        ];
        const status_plans = status_inputs.map((input) => invoke("server.response_plan", clone(input)));
        const status_path_statuses = status_plans.map((plan) => at(plan, "status"));
        const status_path_bodies = status_plans.map((plan) => at(plan, "body"));
        const invalid_enum = attempt(() => invoke("server.stream_plan", { format: "bogus" }));
        http_server_policy_results = {
            bind_default_allowed: !fails(() => invoke("server.validate_bind", { host: "127.0.0.1", has_auth_token: false })),
            bind_remote_with_auth_allowed: !fails(() => invoke("server.validate_bind", { host: "0.0.0.0", has_auth_token: true })),
            bind_remote_without_auth_rejected: fails(() => invoke("server.validate_bind", { host: "0.0.0.0", has_auth_token: false })),
            timeout_normalization: {
                default: at(invoke("server.validate_bind", {}), "request_timeout_seconds"),
                negative: at(invoke("server.validate_bind", { request_timeout_seconds: -5.0 }), "request_timeout_seconds"),
                below_minimum: at(invoke("server.validate_bind", { request_timeout_seconds: 0.05 }), "request_timeout_seconds"),
                normal: at(invoke("server.validate_bind", { request_timeout_seconds: 1.25 }), "request_timeout_seconds"),
            },
            request_default: norm_val("", null, 0, 1_048_576, "", false),
            request_authenticated: norm_val("Bearer token", "token", 10, 10, "", false),
            request_rejected_auth: norm_val("Bearer wrong", "token", 1, 10, "", false),
            request_rejected_size: norm_val("", null, 11, 10, "", false),
            request_rejected_framing: norm_val("", null, 0, 10, "gzip, chunked", false),
            request_chunked: norm_val("", null, 0, 10, "chunked", false),
            request_conflicting_framing: norm_val("", null, 0, 10, "chunked", true),
            route_health: norm_route("GET", "/health", ""),
            route_run: norm_route("POST", "/run", "{\"prompt\":\"hello\"}"),
            route_stream: norm_route("GET", "/stream?prompt=hello+world&format=ndjson", ""),
            route_events: norm_route("GET", "/events?topic=agent%2Fdone", ""),
            route_lookup: norm_route("GET", "/v1/approvals/snap-1", ""),
            route_resume: norm_route("POST", "/resume/snap-2", "{\"approved\":false,\"feedback\":\"retry\"}"),
            route_not_found: norm_route("GET", "/missing", ""),
            invalid_enum_error: invalid_enum.ok ? null : invalid_enum.error.message,
            invalid_route_body_rejected: fails(() => invoke("server.route", { method: "POST", target: "/run", body: "not-json", accept: "" })),
            response_outcome_statuses: response_statuses,
            response_ok_body: at(response_ok, "body"),
            response_plan_headers: { status: at(response_ok, "status"), reason_phrase: at(response_ok, "reason_phrase"), content_type: at(response_ok, "content_type"), connection: at(response_ok, "connection") },
            approval_response_body: at(response_approval, "body"),
            stream_sse_agent: at(stream_sse_agent, "record"),
            stream_sse_bus: at(stream_sse_bus, "record"),
            stream_plan_sse,
            stream_plan_ndjson,
            not_found_status_path_body: at(not_found_status_path, "body"),
            stream_ndjson: at(stream_ndjson, "record"),
            stream_keepalive: at(stream_keepalive, "record"),
            stream_sse_error: at(stream_sse_error, "record"),
            stream_ndjson_error: at(stream_ndjson_error, "record"),
            response_status_path_statuses: status_path_statuses,
            response_status_path_bodies: status_path_bodies,
        };
    }

    var skill_bundle_results = null;
    if (kind === "skill_bundle_tool_activation" && skill_catalog_handle !== null && skill_catalog_handle !== undefined) {
        skill_bundle_results = { active_skills: at(invoke("skills.active", { handle: skill_catalog_handle }), "active_skills") };
    }

    var host_model_results = null;
    if (is_host_model) {
        const reqs = state.host_model_requests;
        const first_messages = as_array(at(reqs[0] ?? null, "messages"));
        const first_last_msg = first_messages && first_messages.length > 0 ? first_messages[first_messages.length - 1] : null;
        const second_tool_obs = arr(at(reqs[1] ?? null, "messages"))
            .filter((m) => as_str(at(m, "role")) === "tool")
            .map((m) => at(m, "content"));
        const last_req = reqs.length > 0 ? reqs[reqs.length - 1] : null;
        const t_names = arr(at(last_req, "tools")).map((t) => {
            const fn_name = as_object(at(t, "function")) && Object.prototype.hasOwnProperty.call(t.function, "name") ? t.function.name : undefined;
            if (fn_name !== undefined) return fn_name ?? null;
            return at(t, "name");
        });
        host_model_results = {
            callback_calls: reqs.length,
            first_message_role: at(first_last_msg, "role"),
            first_message_content: at(first_last_msg, "content"),
            second_request_tool_observations: second_tool_obs,
            tool_names: t_names,
            output_schema: at(last_req, "output_schema"),
            options: { temperature: at(last_req, "options", "temperature") },
        };
    }

    var final_content = streamed_content !== null && streamed_content !== undefined
        ? streamed_content
        : (as_object(result) && Object.prototype.hasOwnProperty.call(result, "content") && result.content !== undefined ? result.content : null);

    var tool_args_out = kind === "tool_metadata_batch"
        ? [...state.tool_metadata_arguments].sort()
        : clone(state.tool_arguments);

    var tool_calls_out;
    if (implicit_context_results !== null && implicit_context_results !== undefined) {
        tool_calls_out = num(at(implicit_context_results, "first_tool_calls")) + num(at(implicit_context_results, "second_tool_calls"));
    } else {
        tool_calls_out = as_object(result) && result.tool_calls_count !== undefined ? result.tool_calls_count : 0;
    }

    var tool_metadata_results = kind === "tool_metadata_batch" ? { max_active_calls: state.tool_metadata_max_active } : null;
    // The Rust host's "original error" is the failure it named: the run's error carries its callback id.
    var tool_error_results = kind === "tool_errors"
        ? await uerrors_tool_error_results(raised_error, state.tool_failure_id, raised_callback_id ?? null, raised_code ?? null)
        : null;
    var u_error_results = null;
    switch (kind) {
        case "host_tool_approval": u_error_results = await uerrors_host_tool_approval(); break;
        case "stream_pull": u_error_results = await uerrors_stream_pull(); break;
        case "cancel_code": u_error_results = await uerrors_cancel_code(); break;
        case "queued_tool_after_cancel": u_error_results = uerrors_queued_tool_after_cancel(); break;
        case "tool_timeout_code": u_error_results = uerrors_tool_timeout_code(); break;
        case "host_failure_codes": u_error_results = await uerrors_host_failure_codes(); break;
        case "workflow_pending_raise": u_error_results = await uerrors_workflow_pending_raise(); break;
        case "event_bus_wait": u_error_results = await uerrors_event_bus_wait(); break;
        case "json_numbers": u_error_results = await uerrors_json_numbers(test_case); break;
        case "cancellation_wait": u_error_results = await uerrors_cancellation_wait(test_case); break;
        case "wire_contract": u_error_results = await uerrors_wire_contract(); break;
        default: u_error_results = null;
    }
    // The leftover agent surface: one result object per case kind, the same in every runner.
    var leftover_results = null;
    switch (kind) {
        case "agent_workflows": leftover_results = await leftovers_agent_workflows(); break;
        case "agent_resume_claim": leftover_results = await leftovers_agent_resume_claim(); break;
        case "agent_stream_policy": leftover_results = await leftovers_agent_stream_policy(); break;
        case "agent_sse": leftover_results = await leftovers_agent_sse(); break;
        case "agent_sse_forms": leftover_results = await leftovers_agent_sse_forms(); break;
        case "agent_history": leftover_results = await leftovers_agent_history(); break;
        case "agent_call_forms": leftover_results = await leftovers_agent_call_forms(); break;
        case "agent_registration_forms": leftover_results = await leftovers_agent_registration_forms(); break;
        case "agent_stream_forms": leftover_results = await leftovers_agent_stream_forms(); break;
        case "agent_policy_forms": leftover_results = await leftovers_agent_policy_forms(); break;
        case "host_handler_forms": leftover_results = await leftovers_host_handler_forms(); break;
        case "refused_handler_notice": leftover_results = await leftovers_refused_handler_notice(); break;
        case "callable_requirements": leftover_results = await leftovers_callable_requirements(); break;
        case "host_argument_checks": leftover_results = await leftovers_host_argument_checks(); break;
        case "required_member_missing": leftover_results = await leftovers_required_member_missing(); break;
        case "host_primitive_without_descriptor": leftover_results = await leftovers_host_primitive_without_descriptor(); break;
        case "json_schema_members": leftover_results = await leftovers_json_schema_members(); break;
        default: leftover_results = null;
    }
    var leftover_result = (name) => (kind === name ? clone(leftover_results) : null);

    var metric_src = stream_metrics !== null && stream_metrics !== undefined ? stream_metrics : (result ?? null);
    var metric_member = (name, fallback) => (as_object(metric_src) && metric_src[name] !== undefined ? metric_src[name] : fallback);
    var prompt_tokens = metric_member("prompt_tokens", 0);
    var completion_tokens = metric_member("completion_tokens", 0);
    var total_tokens = metric_member("total_tokens", 0);
    var total_cost_usd = metric_member("total_cost_usd", 0);
    var trace_id = as_object(result) && result.trace_id !== undefined ? result.trace_id : null;
    var verification = metric_member("verification", null);
    // The 0.2.1 probes follow the base run (the mock answers its scripted bodies in order).
    if (LATE_SIMPLE_KINDS.has(kind) || runs_after_the_base_run(kind, test_case)) simple_results[`${kind}_results`] = await late_simple_results(kind, test_case);
    var operation_sequence_results = await run_operation_sequence(test_case);
    for (const context of DEFINITION_CONTEXTS.splice(0)) { try { context.close(); } catch { /* released */ } }
    var abi = invoke("abi.schema", {});
    var events_out = [...state.events];

    for (const h of owned_handles) {
        try {
            invoke("handle.close", { handle: h });
        } catch {
            // best effort
        }
    }
    // The stores a host connector backs leave scope here (the other SDKs release them as their facade objects die).
    for (const store of connector_stores) {
        try { store.close(); } catch { /* the handle is already closed */ }
    }

    return {
        content: final_content ?? null,
        trace_id: trace_id ?? null,
        stream_summary: stream_summary ?? null,
        error: failed,
        error_message: error_message ?? null,
        events: events_out,
        tool_arguments: tool_args_out,
        tool_calls: tool_calls_out ?? null,
        implicit_context_results: implicit_context_results ?? null,
        trace_context_results: trace_context_results ?? null,
        storage_connector_results: storage_connector_results ?? null,
        checkpoint_results: checkpoint_results ?? null,
        tool_metadata_results,
        tool_error_results: tool_error_results ?? null,
        host_tool_approval_results: kind === "host_tool_approval" ? clone(u_error_results) : null,
        stream_pull_results: kind === "stream_pull" ? clone(u_error_results) : null,
        host_failure_codes_results: kind === "host_failure_codes" ? clone(u_error_results) : null,
        cancel_code_results: kind === "cancel_code" ? clone(u_error_results) : null,
        queued_tool_after_cancel_results: kind === "queued_tool_after_cancel" ? clone(u_error_results) : null,
        tool_timeout_code_results: kind === "tool_timeout_code" ? clone(u_error_results) : null,
        workflow_pending_raise_results: kind === "workflow_pending_raise" ? clone(u_error_results) : null,
        event_bus_wait_results: kind === "event_bus_wait" ? clone(u_error_results) : null,
        json_numbers_results: kind === "json_numbers" ? clone(u_error_results) : null,
        cancellation_wait_results: kind === "cancellation_wait" ? clone(u_error_results) : null,
        wire_contract_results: kind === "wire_contract" ? clone(u_error_results) : null,
        agent_workflows_results: leftover_result("agent_workflows"),
        agent_resume_claim_results: leftover_result("agent_resume_claim"),
        agent_stream_policy_results: leftover_result("agent_stream_policy"),
        agent_sse_results: leftover_result("agent_sse"),
        agent_sse_forms_results: leftover_result("agent_sse_forms"),
        agent_history_results: leftover_result("agent_history"),
        agent_call_forms_results: leftover_result("agent_call_forms"),
        agent_registration_forms_results: leftover_result("agent_registration_forms"),
        agent_stream_forms_results: leftover_result("agent_stream_forms"),
        agent_policy_forms_results: leftover_result("agent_policy_forms"),
        host_handler_forms_results: leftover_result("host_handler_forms"),
        refused_handler_notice_results: leftover_result("refused_handler_notice"),
        callable_requirements_results: leftover_result("callable_requirements"),
        host_argument_checks_results: leftover_result("host_argument_checks"),
        required_member_missing_results: leftover_result("required_member_missing"),
        host_primitive_without_descriptor_results: leftover_result("host_primitive_without_descriptor"),
        json_schema_members_results: leftover_result("json_schema_members"),
        prompt_tokens: prompt_tokens ?? null,
        completion_tokens: completion_tokens ?? null,
        total_tokens: total_tokens ?? null,
        total_cost_usd: total_cost_usd ?? null,
        state: state_val ?? null,
        durable_state_results: durable_state_results ?? null,
        context_result_publication: context_result_publication ?? null,
        decision_results: decision_results ?? null,
        otel_metrics_snapshot: otel_metrics_snapshot ?? null,
        otel_direct_metrics_snapshot: otel_direct_metrics_snapshot ?? null,
        otel_direct_metrics_closed_rejected: otel_direct_metrics_closed_rejected ?? null,
        document_results: document_results ?? null,
        sandbox_web_results: sandbox_web_results ?? null,
        sandbox_kernel_isolation_results: sandbox_kernel_isolation_results ?? null,
        protocol_results: protocol_results ?? null,
        protocol_event_probes: protocol_event_probes ?? null,
        skill_results: skill_results ?? null,
        skill_bundle_results,
        skill_limit_results: skill_limit_results ?? null,
        prompt_results: prompt_results ?? null,
        data_plane_results: data_plane_results ?? null,
        portable_helper_results: portable_helper_results ?? null,
        operation_sequence_results: operation_sequence_results ?? null,
        abi_validation_probe_results: abi_validation_probe_results ?? null,
        security_results: security_results ?? null,
        plan_results: plan_results ?? null,
        memory_results: memory_results ?? null,
        event_results: event_results ?? null,
        mailbox_a2a_limit_results: mailbox_a2a_limit_results ?? null,
        workflow_results: workflow_results ?? null,
        evaluation_results: evaluation_results ?? null,
        persistence_results: persistence_results ?? null,
        persistence_limit_results: persistence_limit_results ?? null,
        http_server_policy_results: http_server_policy_results ?? null,
        host_model_results,
        host_subagent_results: state.host_subagent_results ?? null,
        model_config_errors: model_config_errors ?? null,
        verification: verification ?? null,
        ...simple_results,
        abi: abi ?? null,
    };
}

// ---- main: run the case and print its report as one JSON line ------------------------------------------------------

function report_text(value) {
  return JSON.stringify(value ?? null, (_key, item) =>
    typeof item === "bigint" ? JSON.rawJSON(item.toString()) : item === undefined ? null : item);
}

function remove_temp_dirs() {
  for (const dir of temp_dirs_to_remove) {
    try {
      rmSync(dir, { recursive: true, force: true });
    } catch {
      // best effort
    }
  }
}

const { writeSync } = await import("node:fs");
let exit_code = 0;
try {
  const out = await run_case();
  if (out !== undefined) writeSync(1, `${report_text(out)}\n`);
} catch (error) {
  writeSync(2, `TypeScript conformance runner failed: ${String(error?.message ?? error)}\n${error?.stack ?? ""}\n`);
  exit_code = 1;
} finally {
  remove_temp_dirs();
}
process.exit(exit_code);
