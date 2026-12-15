// The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge. It follows the
// runtime description (sdks/generator/describe/runtime.json) exactly as the other five SDKs do. Node runs the host on one
// thread: a call that serves host callbacks while it blocks (the blocking forms) runs through a Rust pump and answers every
// callback on the calling thread; the async forms run the call on a Rust thread and answer callbacks on the event loop.
import { MessageChannel, type MessagePort } from "node:worker_threads";
import { fromEnvelope, IshError } from "./errors.js";
import { loadNative, registerCallback, type Native } from "./native.js";

/** Any JSON value. */
export type Json = unknown;
/** A JSON object. */
export type JsonObject = { [key: string]: unknown };

// ---- the JSON codec ------------------------------------------------------------------------------------------------

const NON_FINITE: { [text: string]: string } = { NaN: "\u0000ish:NaN\u0000", Infinity: "\u0000ish:+Inf\u0000", "-Infinity": "\u0000ish:-Inf\u0000" };
const rawJSON = (JSON as unknown as { rawJSON: (text: string) => unknown }).rawJSON;

const messageOf = (error: unknown): string => (error instanceof Error ? error.message : String(error));
const nameOf = (error: unknown): string => (error instanceof Error ? error.constructor.name : "Error");

/** The error Rust words for a value the codec cannot encode or decode: code invalid_argument, the codec's own message. */
function invalid(error: unknown): never {
  throw fromEnvelope({ error: messageOf(error), code: "invalid_argument" });
}

function replacer(_key: string, value: unknown): unknown {
  return typeof value === "bigint" ? rawJSON(value.toString()) : typeof value === "number" && !Number.isFinite(value) ? NON_FINITE[String(value)] : value;
}

function bareTokens(text: string): string {
  return Object.entries(NON_FINITE).reduce((out, [token, mark]) => out.replaceAll(JSON.stringify(mark), token), text);
}

/** Compact JSON: bigint values exact, non-finite numbers as the bare tokens NaN, Infinity and -Infinity (Rust refuses them). */
export function encode(value: unknown): string {
  try {
    return bareTokens(JSON.stringify(value, replacer) ?? "null");
  } catch (error) {
    return invalid(error);
  }
}

const isFraction = (source: string): boolean => [".", "e", "E"].some((mark) => source.includes(mark));
const isBeyondSafe = (value: unknown): boolean => typeof value === "number" && Number.isInteger(value) && !Number.isSafeInteger(value);

function exact(_key: string, value: unknown, context: { source: string }): unknown {
  return isBeyondSafe(value) && !isFraction(context.source) ? BigInt(context.source) : value;
}

/** Parses JSON; an integer beyond 2^53 is an exact bigint. */
export function decode(text: string): unknown {
  try {
    return JSON.parse(text, exact as never);
  } catch (error) {
    return invalid(error);
  }
}

// ---- envelopes and errors -------------------------------------------------------------------------------------------

interface Envelope { ok?: boolean; data?: unknown; error?: unknown; code?: unknown; details?: unknown }

function failure(envelope: Envelope, session: Session | undefined): never {
  throw fromEnvelope(envelope, session?.causeOf(envelope));
}

function nullAnswer(): never {
  throw fromEnvelope({ error: "@@NULL_ANSWER@@" });
}

/** The data of a response envelope, or its error: the typed error of its code with Rust's message verbatim. */
export function openEnvelope(text: string | null, session?: Session): unknown {
  const envelope = (text === null ? nullAnswer() : decode(text)) as Envelope | null;
  return envelope?.ok === true ? envelope.data : failure(envelope ?? {}, session);
}

/** A host error as Rust's failure report: {type, message}, plus code and details when it is a typed ISH error. */
export function report(error: unknown): string {
  const typed = error instanceof IshError && error.code !== undefined;
  return encode({ type: nameOf(error), message: messageOf(error), ...(typed ? { code: error.code, details: error.details } : {}) });
}

/** Rust's own error for a state the host found (the client is closed, a handler is not registered, ...). */
export function requireState(native: Native, subject: string, state: string, name?: string): never {
  const payload = encode({ subject, state, name });
  openEnvelope(native.ish_ffi_call("@@REQUIRE_OP@@", payload));
  throw fromEnvelope({ error: `${subject} is ${state}` });
}

// ---- the process: one library, one notify trampoline ----------------------------------------------------------------

/** What a route does with one request: a value, or a pending value only an asynchronous call can wait for. */
export class Pending {
  constructor(readonly run: () => Promise<unknown>) {}
}

/** One request of Rust to the host. */
export interface Ctx { name: string; args: unknown; signal: AbortSignal; id: bigint; core: Core }
export type Route = (ctx: Ctx) => unknown;

/** The handlers of one call, or of a retained session, by callback name; and what ends it. */
export class Session {
  readonly id: number;
  readonly pending = new Map<bigint, AbortController>();
  readonly failures = new Map<bigint, unknown>();
  done: ((text: string) => void) | undefined;
  onClosed: (() => void) | undefined;

  constructor(readonly core: Core, readonly routes: Map<string, Route>, readonly fallback: Route | undefined, readonly closed: string[]) {
    this.id = core.host.nextId();
  }

  /** Starts one request: its cancellation primitive and the route's answer. */
  work(name: string, args: unknown, id: bigint): unknown {
    const controller = new AbortController();
    this.pending.set(id, controller);
    const route = this.routes.get(name) ?? this.fallback;
    return route === undefined ? requireState(this.core.native, "handler", "not_registered", name) : route({ name, args, signal: controller.signal, id, core: this.core });
  }

  /** The host error of the callback an error envelope names (details.callback_id), when this session served it. */
  causeOf(envelope: Envelope): unknown {
    const id = (envelope.details as JsonObject | undefined)?.callback_id;
    return id === undefined ? undefined : this.failures.get(BigInt(id as number));
  }

  keep(id: bigint, error: unknown): void {
    this.failures.set(id, error);
    this.failures.size > 4096 && this.failures.delete(this.failures.keys().next().value as bigint);
  }
}

/** Every session of the process by the id Rust holds as user_data, and the keep-alive of the event loop. */
export class Host {
  readonly sessions = new Map<number, Session>();
  readonly trampoline: unknown;
  private counter = 1;
  private waiting = 0;
  private port: MessagePort | undefined;

  constructor(readonly native: Native) {
    this.trampoline = registerCallback("ish_completion_callback", (id: number | bigint, name: string, args: string, user: number) => this.notify(id, name, args, user));
  }

  nextId(): number {
    return this.counter++;
  }

  /** Keeps the event loop alive while a started call is pending. */
  hold(delta: number): void {
    this.waiting += delta;
    this.port ??= new MessageChannel().port1.on("message", () => undefined);
    this.waiting > 0 ? this.port.ref() : this.port.unref();
  }

  /** The notifier Rust calls from its own threads: it never blocks and never throws. */
  notify(id: number | bigint, name: string, args: string, user: number): void {
    const session = this.sessions.get(user);
    if (session === undefined) return;
    if (BigInt(id) === 0n) this.notice(session, name, args);
    else void serve(this, session, BigInt(id), name, args);
  }

  /** The reserved notices (id 0): none of them runs a handler. */
  notice(session: Session, name: string, args: string): void {
    if (name === "__ish_cancel") session.pending.get(BigInt((decode(args) as { id: number }).id))?.abort();
    else if (name === "__ish_done") session.done?.(args);
    else if (session.closed.includes(name)) this.release(session);
  }

  /** Ends a retained session: it is released and its closed hook runs. */
  release(session: Session): void {
    this.sessions.delete(session.id);
    session.onClosed?.();
  }

  complete(id: bigint, value: unknown): void {
    this.native.ish_ffi_callback_complete(id, encode(value ?? null));
  }

  fail(session: Session, id: bigint, error: unknown): void {
    session.keep(id, error);
    this.native.ish_ffi_callback_fail(id, report(error));
  }
}

let shared: Host | undefined;

/** The process's host over the library `explicit` (or the default lookup) names. */
export function hostFor(explicit?: string): Host {
  const native = loadNative(explicit);
  return (shared ??= new Host(native));
}

async function valueOf(session: Session, name: string, argsText: string, id: bigint): Promise<unknown> {
  const work = session.work(name, decode(argsText), id);
  return work instanceof Pending ? work.run() : work;
}

async function serve(host: Host, session: Session, id: bigint, name: string, argsText: string): Promise<void> {
  try {
    host.complete(id, await valueOf(session, name, argsText, id));
  } catch (error) {
    host.fail(session, id, error);
  } finally {
    session.pending.delete(id);
  }
}

/** One request served on the calling thread (a blocking call): a pending answer is rejected, Rust words the error. */
function serveInline(host: Host, session: Session, id: bigint, name: string, argsText: string): void {
  try {
    const work = session.work(name, decode(argsText), id);
    work instanceof Pending ? host.native.ish_ffi_callback_reject_async(id) : host.complete(id, work);
  } catch (error) {
    host.fail(session, id, error);
  } finally {
    session.pending.delete(id);
  }
}

// ---- the client's core -----------------------------------------------------------------------------------------------

/** What every class made from one client shares. */
export class Core {
  closed = false;
  readonly host: Host;
  readonly native: Native;
  /** The retained sessions (storage connector, fleet, HTTP server) by the handle they serve. */
  readonly retained = new Map<string, Session>();

  constructor(explicit?: string) {
    this.host = hostFor(explicit);
    this.native = this.host.native;
  }

  /** Rust's own `client_closed` error. */
  requireClosed(): never {
    return requireState(this.native, "client", "closed");
  }

  /** A blocking operation: a plain native call, or a pump when the request names a handle a retained session serves. */
  call(operation: string, request: unknown): unknown {
    const payload = encode(request);
    const routed = this.retainedFor(request);
    return routed === undefined ? openEnvelope(this.native.ish_ffi_call(operation, payload)) : this.runBlocking(this.operationCall(operation, payload, routed), undefined);
  }

  /** An asynchronous operation: the call runs on a Rust thread and the event loop stays free. */
  callAsync(operation: string, request: unknown): Promise<unknown> {
    return this.runAsync(this.operationCall(operation, encode(request), undefined), undefined);
  }

  private operationCall(operation: string, payload: string, routed: Session | undefined): Call {
    return { entry: "ish_ffi_call", payload: `{"operation":${JSON.stringify(operation)},"payload":${payload}}`, session: new Session(this, new Map(), undefined, []), mask: 0, events: false, routed };
  }

  retainedFor(request: unknown): Session | undefined {
    const held = Object.values((request ?? {}) as JsonObject).find((value) => typeof value === "string" && this.retained.has(value));
    return held === undefined ? undefined : this.retained.get(held as string);
  }

  /** Runs a call to its end on this thread, serving its callbacks as they come. */
  runBlocking(call: Call, signal: AbortSignal | undefined): unknown {
    const token = new NativeToken(this.native, signal);
    try {
      return openEnvelope(drain(pump(this, call, token.id)), call.session);
    } finally {
      token.release();
    }
  }

  /** Runs a call on a Rust thread; its callbacks are served on the event loop. */
  async runAsync(call: Call, signal: AbortSignal | undefined): Promise<unknown> {
    const token = new NativeToken(this.native, signal);
    try {
      return openEnvelope(await spawn(this, call, token.id), call.session);
    } finally {
      token.release();
    }
  }

  /** Opens a retained session: the entry point answers at once and the session lives until its closed notice. */
  openRetained(open: string, payload: string, session: Session): unknown {
    this.host.sessions.set(session.id, session);
    try {
      return openEnvelope(this.native[open]!(payload, this.host.trampoline, session.id, 0), session);
    } catch (error) {
      this.host.sessions.delete(session.id);
      throw error;
    }
  }
}

/** A call: its entry point, its payload, the handlers it serves and the callback kinds it announces. */
export interface Call { entry: string; payload: string; session: Session; mask: number; events: boolean; routed: Session | undefined }

function spawnFailed(core: Core, session: Session, status: number): never {
  core.host.sessions.delete(session.id);
  throw fromEnvelope({ error: `ish_ffi_spawn_completion failed with status ${status}` });
}

export function spawn(core: Core, call: Call, tokenId: bigint): Promise<string> {
  return new Promise((resolve) => {
    core.host.sessions.set(call.session.id, call.session);
    call.session.done = (text) => {
      core.host.sessions.delete(call.session.id);
      core.host.hold(-1);
      resolve(text);
    };
    const status = core.native.ish_ffi_spawn_completion(call.entry, call.payload, null, core.host.trampoline, call.session.id, tokenId, 0, call.mask) as number;
    status === 0 ? core.host.hold(1) : spawnFailed(core, call.session, status);
  });
}

interface Item { id?: number | bigint; name?: string; args?: string; event?: string; routed?: boolean }

/** The items of a pump: the events of a stream (when the call has events) and, at its end, the response envelope. */
export function* pump(core: Core, call: Call, tokenId: bigint): Generator<string, string> {
  const native = core.native;
  const id = native.ish_ffi_pump_create();
  try {
    spawnPump(core, call, id, tokenId);
    for (;;) {
      const item = decode(native.ish_ffi_pump_next(id) as string) as Item;
      if (item.event !== undefined) yield item.event;
      else if (item.name === "__ish_done") return item.args as string;
      else serveItem(core, call, item);
    }
  } finally {
    native.ish_ffi_pump_release(id);
  }
}

function spawnPump(core: Core, call: Call, id: unknown, tokenId: bigint): void {
  const native = core.native;
  if (call.routed) native.ish_ffi_pump_route(id, core.host.trampoline, call.routed.id);
  const status = native.ish_ffi_pump_spawn(id, call.entry, call.payload, call.events ? 1 : 0, tokenId, 0, call.mask) as number;
  if (status !== 0) spawnFailed(core, call.session, status);
}

function serveItem(core: Core, call: Call, item: Item): void {
  const session = (item.routed ? call.routed : call.session) as Session;
  const id = BigInt(item.id as number);
  id === 0n ? core.host.notice(session, item.name as string, item.args as string) : serveInline(core.host, session, id, item.name as string, item.args as string);
}

/**
 * The pump of one agent run consumed by blocking pulls. Node runs the host on one thread, so while a pull blocks the host
 * answers every callback of the run from this pump: the run and each `agent.stream.advance` it is pulled with run on Rust
 * threads, and what they notify (a request of the host, a notice) queues here until the blocked thread takes it. It lives
 * from the first pull until the end of the run, so a callback that comes between two pulls is not lost.
 */
export class StreamPump {
  private readonly id: unknown;
  private done: string | undefined;

  constructor(private readonly core: Core, private readonly call: Call, tokenId: bigint) {
    const native = core.native;
    this.id = native.ish_ffi_pump_create();
    try {
      if (call.routed) native.ish_ffi_pump_route(this.id, core.host.trampoline, call.routed.id);
      const status = native.ish_ffi_pump_spawn(this.id, call.entry, call.payload, 0, tokenId, 0, call.mask) as number;
      if (status !== 0) spawnFailed(core, call.session, status);
    } catch (error) {
      native.ish_ffi_pump_release(this.id);
      throw error;
    }
  }

  private next(): Item {
    const text = this.core.native.ish_ffi_pump_next(this.id) as string | null;
    return text === null ? (failure({ error: "the pump of the stream was released" }, undefined) as never) : (decode(text) as Item);
  }

  private serve(item: Item): void {
    if (item.name === "__ish_done" && !item.routed) this.done = item.args;
    else serveItem(this.core, this.call, item);
  }

  private spawnCall(operation: string, request: object): void {
    const payload = `{"operation":${JSON.stringify(operation)},"payload":${encode(request)}}`;
    const status = this.core.native.ish_ffi_pump_spawn(this.id, "ish_ffi_call", payload, 0, 0n, 0, 0) as number;
    if (status !== 0) spawnFailed(this.core, this.call.session, status);
  }

  /** The response envelope of the item when it is the answer of the operation (it has the member `answer`), else undefined. */
  private answerOf(item: Item, answer: string): string | undefined {
    const mine = item.name === "__ish_done" && !item.routed && answers(item.args as string, answer);
    return mine ? item.args : undefined;
  }

  /** One operation of the stream, answered when its own response (the one that has the member `answer`) arrives. */
  take(operation: string, request: object, answer: string): unknown {
    this.spawnCall(operation, request);
    for (;;) {
      const item = this.next();
      const text = this.answerOf(item, answer);
      if (text !== undefined) return openEnvelope(text);
      this.serve(item);
    }
  }

  /** The run's response envelope, once the run has ended. */
  finish(): string {
    while (this.done === undefined) this.serve(this.next());
    return this.done;
  }

  /** Ends the pump: what it still holds for a retained session goes back to that session. */
  release(): void {
    this.core.native.ish_ffi_pump_release(this.id);
  }
}

function answers(envelope: string, member: string): boolean {
  const answer = decode(envelope) as Envelope | null;
  return answer?.ok === true && typeof answer.data === "object" && answer.data !== null && member in answer.data;
}

/** Runs a generator to its return value. */
export function drain<T>(items: Generator<unknown, T>): T {
  let step = items.next();
  while (!step.done) step = items.next();
  return step.value;
}

// ---- cancellation -------------------------------------------------------------------------------------------------

/** The cancellation primitive (an AbortSignal) bridged to a native token for the length of one call. */
export class NativeToken {
  readonly id: bigint;
  private unsubscribe: () => void = () => undefined;

  constructor(private readonly native: Native, signal: AbortSignal | undefined) {
    this.id = BigInt(native.ish_ffi_cancellation_token_create());
    if (signal !== undefined) this.follow(signal);
  }

  private follow(signal: AbortSignal): void {
    const cancel = (): unknown => this.native.ish_ffi_cancellation_token_cancel_id(this.id);
    this.unsubscribe = () => signal.removeEventListener("abort", cancel);
    signal.aborted ? cancel() : signal.addEventListener("abort", cancel, { once: true });
  }

  /** Releases the token when the call ends; cancelling afterwards is silent. */
  release(): void {
    this.unsubscribe();
    this.native.ish_ffi_cancellation_token_release(this.id);
  }
}

// ---- classes' handles ------------------------------------------------------------------------------------------------

interface Owned { core: Core; id: string; open: boolean }
const finalizer = new FinalizationRegistry<Owned>((owned) => closeOwned(owned));

function closeOwned(owned: Owned): void {
  try {
    owned.open && owned.core.call("@@CLOSE_OP@@", { handle: owned.id });
  } catch {
    // a finalizer never raises
  } finally {
    owned.open = false;
  }
}

/** The handle of a class: released by close() when the class owns it and, best effort, when the class is garbage collected. */
export class HandleCell {
  private state: "open" | "borrowed" | "closed";
  private readonly owned: Owned;

  constructor(private readonly core: Core, id: string, owns: boolean, private readonly label: string, private readonly subject = "handle") {
    this.owned = { core, id, open: owns };
    this.state = owns ? "open" : "borrowed";
    owns && finalizer.register(this, this.owned, this.owned);
  }

  /** The handle id; Rust's `handle_closed` error once the class is closed. */
  id(): string {
    return this.state === "closed" || this.owned.id === "" ? requireState(this.core.native, this.subject, "closed", this.label || undefined) : this.owned.id;
  }

  /** Whether close() was called. */
  closed(): boolean {
    return this.state === "closed";
  }

  /** Releases the handle when this class owns it (Rust's answer is authoritative); idempotent. */
  close(): void {
    const was = this.state;
    this.state = "closed";
    this.owned.open = false;
    finalizer.unregister(this.owned);
    was === "open" && this.core.call("@@CLOSE_OP@@", { handle: this.owned.id });
  }

  /** The asynchronous counterpart of close(). */
  async closeAsync(): Promise<void> {
    const was = this.state;
    this.state = "closed";
    this.owned.open = false;
    finalizer.unregister(this.owned);
    was === "open" && (await this.core.callAsync("@@CLOSE_OP@@", { handle: this.owned.id }));
  }
}

/** Streams one chunk of a host model answer. */
export class ModelChunks {
  /** @internal */
  constructor(private readonly core: Core, private readonly id: bigint) {}

  /** Sends one partial text of the answer; the handler's result is the final value. */
  send(text: string): void {
    this.core.native.ish_ffi_callback_chunk(this.id, text);
  }
}

/** Sets the members of `values` on a copy of `request` (the handle, the fixed members). */
export function fill<T extends object>(request: T, values: JsonObject): T {
  return { ...request, ...values };
}

/** Sets the members of `values` the request leaves unset (the facade's constructor values). */
export function defaults<T extends object>(request: T, values: JsonObject): T {
  const missing = Object.entries(values).filter(([key]) => (request as JsonObject)[key] === undefined);
  return { ...request, ...Object.fromEntries(missing) };
}

// ---- calls that serve handlers ---------------------------------------------------------------------------------------

/** Something that answers Rust's requests for one callback name. */
export interface Routable {
  /** @internal */
  route(): Route;
}
/** Handlers by the callback name they serve; an absent one is not registered. */
export type Handlers = { [name: string]: Routable | undefined };

function routesOf(handlers: Handlers): Map<string, Route> {
  const given = Object.entries(handlers).filter(([, handler]) => handler !== undefined);
  return new Map(given.map(([name, handler]) => [name, (handler as Routable).route()]));
}

/** The names of the handlers given, sorted (Rust's own order), without the `except` ones (served like the others, but never declared to Rust). */
export function namesOf(handlers: Handlers, except: string[] = []): string[] {
  return Object.keys(handlers).filter((name) => handlers[name] !== undefined && !except.includes(name)).sort();
}

/** One route serving every callback name from a table of handlers (a name that is not in the table is not registered). */
export function tableRoute(handlers: Handlers): Route {
  return (ctx) => {
    const handler = handlers[ctx.name];
    return handler === undefined ? requireState(ctx.core.native, "handler", "not_registered", ctx.name) : handler.route()(ctx);
  };
}

/** A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments. */
export function selectedRoute(handlers: Handlers, field: string, subject: string): Route {
  return (ctx) => {
    const key = String((ctx.args as JsonObject)[field] ?? "");
    const handler = handlers[key];
    return handler === undefined ? requireState(ctx.core.native, subject, "not_registered", key) : handler.route()({ ...ctx, name: key });
  };
}

/** A call of an entry point with the handlers it serves. */
export function makeCall(core: Core, entry: string, payload: unknown, handlers: Handlers, fallback: Routable | undefined, mask: number, events = false): Call {
  const session = new Session(core, routesOf(handlers), fallback?.route(), []);
  return { entry, payload: encode(payload), session, mask, events, routed: undefined };
}

/** A blocking call of an operation that serves the named handlers (`registered_handlers`). */
export function handlersCall(core: Core, operation: string, request: object, handlers: Handlers): Call {
  const payload = { operation, payload: { ...request, registered_handlers: namesOf(handlers) } };
  const call = makeCall(core, "ish_ffi_call_with_completion_handlers", payload, handlers, undefined, 0);
  return { ...call, routed: core.retainedFor(request) };
}

/** Runs the call that ends a retained session's class: the closing handler, its answer ignored. */
export function fireAndForget(core: Core, handler: Routable | undefined): void {
  const answer = handler?.route()({ name: "", args: null, signal: new AbortController().signal, id: 0n, core });
  answer instanceof Pending && answer.run().catch(() => undefined);
}

/** The ids of an entry class's handlers that Rust may not be given: the names the request does not declare. */
export function onlyNames(core: Core, handlers: Handlers, allowed: string[]): void {
  const extra = Object.keys(handlers).find((name) => !allowed.includes(name));
  extra === undefined || requireState(core.native, "handler", "not_registered", extra);
}

/** The handle a creator answered: Rust's answer carries it; an answer without one is an error of the call. */
export function handleOf(handle: string | null | undefined): string {
  return handle ?? failure({ error: "the call answered no handle" }, undefined);
}

/** The names a call registers (`registered_handlers`): the primary handler's name, then the reserved callback names given. */
export function registeredNames(primary: string | null | undefined, routes: Handlers): string[] {
  return [...(primary === undefined || primary === null ? [] : [primary]), ...namesOf(routes)];
}
