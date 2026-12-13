// Hand-written koffi kernel over the libish_core C ABI. It is operation-agnostic: native calls, response envelopes,
// callback sessions and cancellation tokens. generated/library.ts finds, loads and checks the library;
// generated/native.ts says which entry point backs which export.
//
// Threading. Rust calls host callbacks from its own threads and koffi runs a callback on the JS thread that registered
// it, so a native call that blocks that thread would deadlock as soon as Rust calls back. Every entry point with host
// callbacks therefore runs on a Rust-owned thread (ish_ffi_spawn_completion):
//  - an asynchronous call returns at once; handlers run on the event loop, concurrently, and Rust reports the result
//    through notify(0, "__ish_done"). A ref'd message port keeps the event loop alive while a call is pending;
//  - a synchronous call (policy callbacks, a synchronous storage connector, a synchronous stream) runs through a Rust
//    pump: its callbacks, the requests of the storage connector it names and the events Rust pulls from its stream
//    queue in Rust while this thread blocks in ish_ffi_pump_next and serves them inline until "__ish_done".
// Nothing thrown in a callback may reach Rust (koffi would turn it into 0): a failure goes to ish_ffi_callback_fail as
// Rust's failure report (report), and the host error stays here as the cause of the error envelope that names it.
// JSON crosses with the generated SDK's exact codec (install). Rust abandons (`__ish_cancel`) every request still
// pending when a call ends. Cancellation tokens are Rust's checked ids: a stale, foreign or released id is a status
// code that becomes an exception. The trampolines route by session id and tolerate unknown ids; libish_core pins itself.
import koffi from "koffi";
import { MessageChannel, type MessagePort } from "node:worker_threads";
import { loadLibrary, type Native } from "./generated/library.js";

type Role = "payload" | "notify" | "user" | "token" | "timeout" | "mask";
/** A native entry point: its koffi prototype, its parameter roles in order, and whether the export returns the response
 * envelope itself rather than its data. */
export interface Entry { proto: string; args: readonly Role[]; raw?: boolean }
type Text = string | Promise<string>;
/** A host handler; `signal` aborts when Rust abandons that request ("__ish_cancel"); `callbackId` is the id of the
 * completion request it serves. */
type Handler = (json: string, signal?: AbortSignal, callbackId?: string) => Text;
/** Host handlers of one call; `policy` is the synchronous decision served on the blocked thread (runBridged). */
export interface Handlers extends Partial<Record<"tool" | "lifecycle" | "model" | "draft" | "storage" | "policy_async" | "on_event", Handler | undefined>> {
  event?: ((json: string) => void) | undefined; policy?: ((json: string) => Text) | undefined; handle?: string | undefined;
}
/** One call: its handlers, token id, connector handle, pending result and the abort controllers of its pending requests. */
interface Session { h: Handlers; token?: bigint; handle?: string; done?: (raw: string) => void; requests?: Map<bigint, AbortController> }
type Failure = { error?: string | undefined; code?: string | undefined; details?: unknown };
/** One item of a pump: a request or notice (id, name, args; `routed` when the routed session sent it) or a stream event. */
type Item = { id?: number | bigint; name?: string; args?: string; event?: string; routed?: boolean };

const RESERVED: Record<string, keyof Handlers> = {
  __ish_policy_decision: "policy_async", __ish_lifecycle: "lifecycle", __ish_model: "model", __ish_storage: "storage", __ish_draft_model: "draft", __ish_event: "on_event",
};
const MASK: [keyof Handlers, number][] = [["policy_async", 1], ["lifecycle", 2], ["model", 4], ["draft", 16], ["on_event", 32]];
const message = (error: unknown): string => String((error as Error)?.message ?? error);
/** The exception of a token status of Rust (1 unknown or released id, 3 id 0; ish_ffi_spawn_completion: 2 unknown). */
const tokenStatus = (status: number, gone = "released"): void => {
  if (status !== 0) throw new Error(status === 3 ? "Invalid cancellation token" : `Unknown or ${gone} cancellation token`);
};
/** The host error of each failed callback by callback id (bounded like Rust's own record); an error envelope naming the id
 * (details.callback_id) gets exactly that object as its cause. */
const causes = new Map<string, unknown>();
const keep = (id: string, error: unknown): void => void (causes.set(id, error).size > 4096 && causes.delete(causes.keys().next().value!));
/** The generated SDK's typed errors (the exception of an error envelope, by code, and their base class) and its exact
 * JSON codec; until install, plain errors and the JSON built-ins. */
let typed = (f: Failure, cause: unknown): Error => Object.assign(new Error(f.error, cause === undefined ? undefined : { cause }),
  f.code === undefined ? {} : { code: f.code }, f.details === undefined ? {} : { details: f.details });
let base: Function = class {}, parse: (text: string) => unknown = JSON.parse, stringify: (value: unknown) => string = JSON.stringify;
export const install = (sdk: { errors: typeof typed; base: Function; parse: typeof parse; stringify: typeof stringify }): void =>
  void ({ errors: typed, base, parse, stringify } = sdk);
/** A host error as Rust's failure report: {type, message}, plus code and details when it is one of the SDK's typed errors. */
export const report = (error: unknown): string => stringify({
  type: error instanceof Error ? (error.name === "Error" ? error.constructor.name : error.name) : "Error", message: message(error),
  ...(error instanceof base ? { code: (error as Failure).code, details: (error as Failure).details } : {}) });

/** The data of an ISH response envelope, or its error thrown with its code and details. */
export function envelope(raw: string): unknown {
  let parsed: unknown;
  try { parsed = parse(raw); } catch (cause) { throw new Error("ISH returned invalid JSON", { cause }); }
  if (!(parsed instanceof Object) || !("ok" in parsed)) throw new Error("ISH returned an invalid response envelope");
  const f = parsed as Failure & { ok?: boolean; data?: unknown };
  if (f.ok) return f.data;
  const id = String((f.details as { callback_id?: unknown } | null | undefined)?.callback_id), cause = causes.get(id);
  causes.delete(id);
  throw typed(f, cause);
}

export class Kernel {
  readonly version: number;
  private readonly n: Native; // every ish.h entry point by name (generated/library.ts)
  private readonly sessions = new Map<number, Session>();
  private readonly tramp: unknown; // the notify trampoline
  private keepAlive: MessagePort | undefined; // a listening port, ref'd while a call is pending
  private nextId = 1;
  private pending = 0;

  constructor(path?: string) {
    ({ native: this.n, version: this.version } = loadLibrary(path));
    this.tramp = koffi.register((id: number | bigint, n: string, a: string, u: number) => this.notify(id, n, a, u),
      koffi.pointer("ish_completion_callback"));
  }

  private complete = (id: number | bigint, text: Text | undefined): unknown =>
    this.n.ish_ffi_callback_complete!(id, text === undefined ? "null" : String(text));
  private fail = (id: number | bigint, error: unknown): unknown =>
    (keep(String(id), error), this.n.ish_ffi_callback_fail!(id, report(error)));

  /** Partial output of the streaming request `id` (`ish_ffi_callback_chunk`). */
  chunk = (id: string | number | bigint, text: string): void => void this.n.ish_ffi_callback_chunk!(BigInt(id), text);

  call(operation: string, payloadJson: string): string {
    return text(this.n.ish_ffi_call!(operation, payloadJson));
  }
  callAsync(operation: string, payloadJson: string): Promise<string> {
    return this.start("ish_ffi_call", request(operation, payloadJson), { h: {} }, 0);
  }

  // ---- cancellation tokens: Rust's checked ids ---------------------------------------------------------------------
  newToken = (): bigint => BigInt(this.n.ish_ffi_cancellation_token_create!());
  cancelToken = (t: bigint): void => tokenStatus(this.n.ish_ffi_cancellation_token_cancel_id!(t));
  freeToken = (t: bigint): void => tokenStatus(this.n.ish_ffi_cancellation_token_release!(t), "already released");

  /** Open a callback session; returns its id and the value of every argument role. */
  private begin(payload: string, s: Session, timeout: number): [number, Record<Role, unknown>] {
    const id = this.nextId++;
    this.sessions.set(id, s);
    return [id, {
      payload, user: id, token: s.token ?? 0n, timeout, notify: this.tramp,
      mask: MASK.reduce((mask, [kind, bit]) => mask | (s.h[kind] ? bit : 0), 0),
    }];
  }
  /** Start a completion entry point on a Rust thread; resolves with its response envelope at "__ish_done". */
  private start(name: string, payload: string, s: Session, timeout: number): Promise<string> {
    return new Promise((resolve, reject) => {
      const [id, v] = this.begin(payload, s, timeout);
      s.done = (raw) => { this.sessions.delete(id); this.hold(-1); resolve(raw); };
      const status = this.n.ish_ffi_spawn_completion!(name, v.payload, null, v.notify, v.user, v.token, v.timeout, v.mask) as number;
      if (status === 0) return this.hold(1);
      this.sessions.delete(id);
      reject(new Error(status === 2 ? "Unknown or released cancellation token" : `libish_core could not start ${name} (status ${status})`));
    });
  }
  /** Keep the event loop alive while a started call is pending. */
  private hold(delta: number): void {
    this.pending += delta;
    const port = (this.keepAlive ??= new MessageChannel().port1.on("message", () => undefined));
    if (this.pending > 0) port.ref(); else port.unref();
  }

  /** Completion entry point: handlers may be async and run concurrently. `signal` cancels cooperatively. */
  runAsync = (entry: Entry, payload: string, h: Handlers, signal?: AbortSignal, timeout = 0): Promise<string> =>
    this.guarded(signal, async (token) => this.result(entry, await this.start(nameOf(entry), payload, { h, token }, timeout)));
  /** `call` with a fresh token that `signal` cancels (an aborted signal cancels it before the call: Rust refuses it). */
  async guarded<T>(signal: AbortSignal | undefined, call: (token: bigint) => Promise<T>): Promise<T> {
    const token = this.newToken(), abort = () => this.cancelToken(token);
    signal?.addEventListener("abort", abort, { once: true });
    if (signal?.aborted) abort();
    try { return await call(token); } finally { signal?.removeEventListener("abort", abort); this.freeToken(token); }
  }
  private result = (entry: Entry, raw: string): string => (entry.raw ? raw : stringify(envelope(raw) ?? null));

  /** A blocking call whose callbacks (policy, tools, model, lifecycle, the events of its stream: `event`, and the requests
   * of the storage connector `h.handle`) are served on this thread while it waits. */
  runBridged(entry: Entry, payload: string, h: Handlers, token?: bigint): string {
    const items = this.bridged(entry, payload, h, token, h.event !== undefined);
    for (let next = items.next(); ; next = items.next()) if (next.done) return next.value; else h.event!(next.value);
  }
  /** runBridged as a generator of the events of its stream (`events`: Rust pulls the payload's stream_handle); returns
   * the result. Leaving it early leaves the run pending: close its stream and pull the generator to its end. */
  *bridged(entry: Entry, payload: string, h: Handlers, token?: bigint, events = true): Generator<string, string> {
    const tok = token ?? this.newToken();
    try { return this.result(entry, yield* this.pumped(nameOf(entry), payload, { ...h, policy_async: h.policy }, tok, h.handle, events)); }
    finally { if (token === undefined) this.freeToken(tok); }
  }
  /** `ish_ffi_call` for an operation that reaches a storage connector: its requests for `handle` are answered by `cb`. */
  callWithStorage(operation: string, payloadJson: string, handle: string, cb: (json: string) => string): string {
    return this.pump("ish_ffi_call", request(operation, payloadJson), { storage: cb }, 0n, handle);
  }
  /** Run `name` on a Rust thread and serve its callbacks (and the requests of connector `handle`) here until it ends. */
  private pump(name: string, payload: string, h: Handlers, token: bigint, handle?: string): string {
    const items = this.pumped(name, payload, h, token, handle, false);
    for (let next = items.next(); ; next = items.next()) if (next.done) return next.value;
  }
  private *pumped(name: string, payload: string, h: Handlers, token: bigint, handle: string | undefined, events: boolean): Generator<string, string> {
    const pump = this.n.ish_ffi_pump_create!(), s: Session = { h, token };
    const [, v] = this.begin(payload, s, 0), connector = [...this.sessions].find(([, c]) => handle && c.handle === handle);
    try {
      if (connector) this.n.ish_ffi_pump_route!(pump, this.tramp, connector[0]);
      const status = this.n.ish_ffi_pump_spawn!(pump, name, payload, events ? 1 : 0, token, 0, v.mask) as number;
      if (status !== 0) throw new Error(status === 2 ? "Unknown or released cancellation token" : `libish_core could not start ${name} (status ${status})`);
      for (;;) {
        const item = JSON.parse(text(this.n.ish_ffi_pump_next!(pump))) as Item;
        if (item.event !== undefined) yield item.event;
        else if (item.name === "__ish_done") {
          return item.args!;
        } else if (item.name!.endsWith("_closed") && connector) {
          this.sessions.delete(connector[0]);
        } else if (BigInt(item.id!) !== 0n) {
          // A routed session's own requests (a handler a Rust handle keeps) are served by that session's handler.
          const kind = RESERVED[item.name!] ?? "tool", own = item.routed && kind === "tool" ? connector?.[1].h.tool : undefined;
          const handler = (own ?? h[kind]) as Handler | undefined;
          try { this.now(item.id!, handler ? handler(input(kind, item.name!, item.args!), undefined, String(item.id)) : missing(item.name!)); } catch (error) { this.fail(item.id!, error); }
        }
      }
    } finally {
      this.n.ish_ffi_pump_release!(pump);
      this.sessions.delete(v.user as number);
    }
  }
  /** A blocked thread cannot await: a pending result is not completed but rejected, and Rust ends the call with
   * async_handler_in_sync_call. */
  private now = (id: number | bigint, out: Text): unknown => typeof (out as Promise<string> | null)?.then === "function"
    ? ((out as Promise<string>).then(undefined, () => undefined), this.n.ish_ffi_callback_reject_async!(id)) : this.complete(id, out);

  /** Open a host-backed persistence handle; its requests are served on this thread's event loop. */
  openStorage(entry: Entry, options: string, handler: Handler): string {
    const session: Session = { h: { storage: handler } };
    return (session.handle = (JSON.parse(this.retain(entry, options, session)) as { handle: string }).handle);
  }
  /** Whether connector `handle` is served by this thread's event loop. */
  serves = (handle: string): boolean => [...this.sessions.values()].some((s) => s.handle === handle);
  /** An entry point whose handlers outlive the call (a connector, an async fleet), served on this thread's event loop
   * until Rust's `__ish_*_closed` notice; returns the response data as JSON. */
  openRetained = (entry: Entry, payload: string, h: Handlers): string => this.retain(entry, payload, h.handle === undefined ? { h } : { h, handle: h.handle });
  private retain(entry: Entry, payload: string, s: Session): string {
    const [id, v] = this.begin(payload, s, 0);
    try { return stringify(envelope(text(this.n[nameOf(entry)]!(...entry.args.map((role) => v[role]))))); }
    catch (error) { this.sessions.delete(id); throw error; }
  }

  // ---- callbacks from Rust: nothing thrown here may reach Rust ----------------------------------------------------
  private notify(id: number | bigint, name: string, args: string, u: number): void { // koffi passes a uint64 as a number when it fits
    const s = this.sessions.get(u);
    if (BigInt(id) !== 0n) return this.settle(id, s, args, name);
    if (name === "__ish_done") s?.done?.(args);
    else if (name.endsWith("_closed")) this.sessions.delete(u);
    else if (name === "__ish_cancel") {
      const { id: abandoned, reason } = JSON.parse(args) as { id: number; reason: string };
      s?.requests?.get(BigInt(abandoned))?.abort(new DOMException(`ISH abandoned the host request (${reason})`, "AbortError"));
    }
  }
  private settle(id: number | bigint, s: Session | undefined, args: string, name: string): void {
    const kind = RESERVED[name] ?? "tool";
    const key = BigInt(id), abort = new AbortController(), handler = s?.h[kind] as Handler | undefined;
    (s ? (s.requests ??= new Map()) : new Map()).set(key, abort);
    Promise.resolve(input(kind, name, args)).then((json) => (handler ? handler(json, abort.signal, String(id)) : missing(name)))
      .then((text) => this.complete(id, text), (error: unknown) => this.fail(id, error)).catch(() => undefined)
      .finally(() => s?.requests?.delete(key));
  }
}

const text = (owned: string | null): string => owned ?? missingResponse();
const missingResponse = (): never => { throw new Error("ISH returned no response"); };
const nameOf = (entry: Entry): string => /ish_ffi_\w+/.exec(entry.proto)![0];
const request = (operation: string, payload: string): string => `{"operation":${JSON.stringify(operation)},"payload":${payload}}`;
/** A handler's input: a tool call is `{name, arguments}`, any other request its arguments. */
const input = (kind: string, name: string, args: string): string => (kind === "tool" ? `{"name":${JSON.stringify(name)},"arguments":${args}}` : args);
const missing = (name: string): never => { throw new Error(`no host handler registered for '${name}'`); };

let shared: Kernel | undefined;
/** The process's kernel over the library generated/library.ts loads (`path`, else its lookup); a later `path` naming
 * another file fails there. */
export function kernel(path?: string): Kernel {
  if (shared) loadLibrary(path);
  return (shared ??= new Kernel(path));
}
