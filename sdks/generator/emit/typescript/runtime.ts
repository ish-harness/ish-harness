// The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge. It follows the
// runtime description (sdks/generator/describe/runtime.json) exactly as the other five SDKs do. Node runs the host on one
// thread: a call that serves host callbacks while it blocks (the blocking forms) runs through a Rust pump and answers every
// callback on the calling thread; the async forms run the call on a Rust thread and answer callbacks on the event loop.
import { types } from "node:util";
import { MessageChannel, threadId, type MessagePort } from "node:worker_threads";
import { fromEnvelope, hostError, IshError, openText } from "./error-core.js";
import { loadNative, nodeSide, type Native } from "./native.js";
import { OPERATIONS, SHAPES, type Ref, type StructShape } from "./shapes.js";

/** A JSON object. */
export type JsonObject = { [key: string]: unknown };

/** The bit a blocking call or pull or-es into the `handlers` argument it spawns with: Rust then serves its handlers one at a time. */

// ---- the JSON codec ------------------------------------------------------------------------------------------------

const rawJSON = (JSON as unknown as { rawJSON: (text: string) => unknown }).rawJSON;

/** What the codec writes for a value JSON has no form of its own: bytes as base64 text (in any-JSON content as in a typed member), a date refused
 * (runtime.json json_codec: only JSON values are sent; a date is sent as the text the caller chose). `raw` is the value before its toJSON. */
function encodeRaw(raw: unknown, value: unknown): unknown {
  if (raw instanceof Uint8Array) return Buffer.from(raw.buffer, raw.byteOffset, raw.byteLength).toString("base64");
  if (raw instanceof Date) return openEnvelope(loadNative().ish_ffi_union_variant("WireDate", "null") as string | null);
  return hostMembers(raw, value);
}

/** An object that holds members beside its visible ones, written with them recorded under one member: Rust folds the record into the
 * object (`HostRecords`, or the walk of a request), so nothing is asked about one object at a time. The mark is a number Rust refuses
 * anywhere else, so nothing a caller writes is taken for a record. */
function hostMembers(raw: unknown, value: unknown): unknown {
  if (typeof raw !== "object" || raw === null || ![HIDDEN, EXTRA, NULLS].some(symbol => symbol in raw)) return value;
  recordMarks++;
  return { ...Object.fromEntries(Object.entries(raw)), "\u0000ish": [rawJSON("1e+9990"), extraOf(raw), hiddenOf(raw), itemsOf(nullsOf(raw as JsonObject))] };
}

let recordMarks = 0; // records written so far
let floatMarks = 0; // marks written so far: a text with a new one is rewritten by Rust
/** A number JSON.stringify has no exact form for: a bigint as its digits, a non-finite number as its literal (`bareTokens`). */
function encodeNumber(written: unknown): unknown {
  return typeof written === "bigint" ? rawJSON(written.toString()) : typeof written === "number" && !Number.isFinite(written) ? (floatMarks++, rawJSON(`${new BigUint64Array(new Float64Array([written]).buffer)[0]}e+9998`)) : written;
}

/** Encode each value as its wire representation. */
function encodeReplacer(this: JsonObject, key: string, value: unknown): unknown {
  return encodeNumber(encodeRaw(this[key], value));
}

/** Refuse a text past the wire depth, then replace the bits of non-finite floats with their bare tokens using the core's wire codec. */
function bareTokens(text: string, marks: number): string {
  if (loadNative().ish_ffi_wire_depth(text) !== null) throw hostError("encode_failed");
  return floatMarks === marks ? text : (openEnvelope(loadNative().ish_ffi_union_variant("BareTokens", text) as string | null) as { text: string }).text;
}

function callMask(mask: number, allowAsync: boolean): number {
  return (openEnvelope(loadNative().ish_ffi_union_variant("CallMask", JSON.stringify([mask >>> 0, allowAsync])) as string | null) as { mask: number }).mask;
}

/** The operation envelope used by Rust's completion entry. */
function callEnvelope(operation: string, payload: string): string {
  return (openEnvelope(loadNative().ish_ffi_union_variant("CallEnvelope", JSON.stringify([operation, payload])) as string | null) as { text: string }).text;
}

/** A text that records were written into, with Rust having folded them into their objects. */
function folded(text: string, records: number): string {
  return recordMarks === records ? text : (openEnvelope(loadNative().ish_ffi_union_variant("HostRecords", text) as string | null) as { text: string }).text;
}

/** Compact JSON: bigint values exact, non-finite numbers as the bare tokens NaN, Infinity and -Infinity (Rust refuses them). */
export function encode(value: unknown): string {
  try {
    const marks = floatMarks, records = recordMarks;
    const text = folded(JSON.stringify(value ?? null, encodeReplacer) as string, records);
    return bareTokens(text, marks);
  } catch (error) {
    throw error instanceof IshError ? error : hostError("encode_failed", {}, error);
  }
}

// Rust selects the host representation for each number literal.
type NumberAction = { parse: "bigint" | "number"; wire: "raw" | "number" };

/** Parse native numbers through a value converter; other JSON values pass through unchanged. */
function parseNumbers(text: string, visit: (value: number, source: string) => unknown): unknown {
  return JSON.parse(text, ((key: string, value: unknown, context: { source: string }) => typeof value === "number" ? visit(value, context.source) : value) as never) as unknown;
}

function numberActions(sources: string[]): NumberAction[] {
  return (openEnvelope(loadNative().ish_ffi_union_variant("JsonNumbers", `{"host_actions":[${sources.join(",")}]}`) as string | null) as { actions: NumberAction[] }).actions;
}

/** Parses JSON text using Rust's number representation decisions. */
function parseJson(text: string): unknown {
  const sources: string[] = [];
  const read = parseNumbers(text, (value, source) => (sources.push(source), value));
  const actions = sources.length ? numberActions(sources) : [];
  let index = 0;
  const materialize = { bigint: BigInt, number: Number };
  if (!sources.length) return read;
  return parseNumbers(text, (_value, source) => materialize[actions[index++]!.parse](source));
}

/** Parses JSON; an integer beyond 2^53 is an exact bigint. */
export function decode(text: string): unknown {
  try {
    return parseJson(text);
  } catch (error) {
    if (error instanceof IshError) throw error;
    throw hostError("decode_failed", {}, error);
  }
}

type Walk = (value: never, of: never, plan: Plan) => unknown;

/** Ask Rust about a whole request or response: one call, whatever the values inside. */
function wireWalk(name: string, text: string, parse: (raw: string) => unknown): unknown {
  const native = loadNative();
  const answer = native.ish_ffi_union_variant(name, text) as string | null;
  return openText(answer, (raw) => native.ish_ffi_envelope_normalize(raw) as string | null, parse);
}

/** What Rust found in an answer as a whole (`WireDecode`): a tree beside the value, as far as there is something to build. */
type Plan = { f?: { [key: string]: Plan }; m?: { [key: string]: Plan }; i?: Plan[]; v?: string } | null | undefined;

export function decodeShape(value: unknown, ref: Ref): unknown {
  if (ref === 0) return value;
  const answer = wireWalk("WireDecode", encode({ ref, value }), parseJson) as { value: unknown; plan: Plan };
  return materialize(answer.value, ref, answer.plan);
}

/** Rust's checked value as the types of the host: nothing is asked about one value of it again. */
function materialize(value: unknown, ref: Ref, plan: Plan): unknown {
  if (ref === 0) return value;
  if (typeof ref !== "string") return (DECODE_WALKS[ref[0]] as Walk)(value as never, ref[1] as never, plan);
  return (SCALARS[ref] ?? asRead)(value);
}

const asRead = (value: unknown): unknown => value;

/** The scalar kinds whose host type is not what JSON reads: bytes and floating-point numbers. */
const SCALARS: { [kind: string]: typeof asRead } = {
  y: (value) => new Uint8Array(Buffer.from(value as string, "base64")),
  n: Number,
};

const NULLS = Symbol("ish.nulls");

function nullsOf(value: JsonObject): Set<string> | undefined {
  return (value as { [NULLS]?: Set<string> })[NULLS];
}

function noteNull(out: JsonObject, key: string): void {
  const nulls = nullsOf(out) ?? new Set<string>();
  Object.defineProperty(out, NULLS, { value: nulls, enumerable: false, configurable: true });
  nulls.add(key);
}

function decodeKnownMember(out: JsonObject, key: string, item: unknown, ref: Ref, plan: Plan): void {
  if (item === null) noteNull(out, key);
  else if (item !== undefined) out[key] = materialize(item, ref, plan);
}

/** The members a type does not show (the ones the SDK fills, such as a handle): kept off the value's public members, so no print or
 * serialisation shows them, and read by the SDK through `hiddenOf`. */
const HIDDEN = Symbol("ish.hidden");

export function hiddenOf(value: unknown): JsonObject {
  const kept = typeof value === "object" && value !== null ? (value as { [HIDDEN]?: JsonObject })[HIDDEN] : undefined;
  return kept === undefined ? NO_MEMBERS : kept;
}

const NO_MEMBERS: JsonObject = Object.freeze(Object.create(null));

function hiddenStore(out: JsonObject): JsonObject {
  const held = (out as { [HIDDEN]?: JsonObject })[HIDDEN];
  if (held !== undefined) return held;
  const made: JsonObject = {};
  Object.defineProperty(out, HIDDEN, { value: made, enumerable: false, configurable: true });
  return made;
}

function decodeHidden(out: JsonObject, key: string, item: unknown, ref: Ref, plan: Plan): void {
  const kept = hiddenStore(out);
  if (item !== null && item !== undefined) kept[key] = materialize(item, ref, plan);
}

type MemberDecoder = (out: JsonObject, extra: JsonObject, key: string, item: unknown, shape: StructShape, plan: Plan) => void;

/** How each kind of member of a struct is decoded: the shape table says which kind a member is (`route`), a member it does not list is
 * an unknown one (`extra` when the type keeps those, `drop` when it is closed). */
const DECODE_MEMBERS: { [route: string]: MemberDecoder } = {
  known: (out, _extra, key, item, shape, plan) => decodeKnownMember(out, key, item, shape.fields[key]!, plan),
  hidden: (out, _extra, key, item, shape, plan) => decodeHidden(out, key, item, shape.fields[key]!, plan),
  extra: (_out, extra, key, item) => { extra[key] = item; },
  drop: () => undefined,
};


/** The members a `keep` type does not know: kept to round-trip, and not a member of the value (nothing prints or serialises them). */
const EXTRA = Symbol("ish.extra");

export function extraOf(value: unknown): JsonObject {
  const kept = typeof value === "object" && value !== null ? (value as { [EXTRA]?: JsonObject })[EXTRA] : undefined;
  return kept === undefined ? NO_MEMBERS : kept;
}

/** The unknown members of a `keep` type stay off the value; any other open type shows them as `extra`. */
function decodeAttachExtra(out: JsonObject, extra: JsonObject, keep: boolean): JsonObject {
  if (Object.keys(extra).length === 0) return out;
  if (keep) Object.defineProperty(out, EXTRA, { value: extra, enumerable: false, configurable: true });
  else out.extra = extra;
  return out;
}

/** The hook `util.inspect` (and so `console.log`) asks for a value's text. */
export const INSPECT: unique symbol = Symbol.for("nodejs.util.inspect.custom") as never;

type DebugField = { key: string; action: "keep" | "secret" | "pairs" | "nested"; shown: unknown; children: DebugField[] };

/** Snapshot host values for the core's complete display plan; a value stays the text the codec wrote, so no integer is rounded. */
function debugMember(value: object, key: string): string {
  const item = (value as JsonObject)[key];
  try {
    return `{"key":${JSON.stringify(key)},"undefined":${item === undefined},"value":${encode(item)}}`;
  } catch {
    return JSON.stringify({ key, unavailable: true });
  }
}

function displayFields(value: object, fields: DebugField[]): object {
  const copy = Object.create(Object.getPrototypeOf(value) as object) as JsonObject;
  Object.defineProperty(copy, INSPECT, { value: undefined });
  const display: Record<DebugField["action"], (field: DebugField) => unknown> = {
    keep: field => (value as JsonObject)[field.key],
    nested: field => displayFields((value as JsonObject)[field.key] as object, field.children),
    secret: field => field.shown,
    pairs: field => field.shown,
  };
  for (const field of fields) Object.defineProperty(copy, field.key, { value: display[field.action](field), enumerable: true });
  return copy;
}

/** What `util.inspect` shows, using the core's single recursive display plan. */
export function shown(value: object, secret: readonly string[], dropped: readonly string[], pairs: readonly string[]): object {
  try {
    const members = Object.keys(value).map(key => debugMember(value, key));
    const plan = openEnvelope(loadNative().ish_ffi_union_variant("DebugObject", `{"members":[${members.join(",")}],"secret":${JSON.stringify(secret)},"dropped":${JSON.stringify(dropped)},"pairs":${JSON.stringify(pairs)}}`) as string | null) as { fields: DebugField[] };
    return displayFields(value, plan.fields);
  } catch (error) {
    unheard(error);
    return Object("@@REDACTED@@") as object;
  }
}

/** The route of a member its type does not list, by whether the type is open. */
const UNLISTED: { [open: string]: string } = { true: "extra", false: "drop" };

function decodeStruct(value: unknown, name: string, plan: Plan): JsonObject {
  const object = value as JsonObject;
  const shape = SHAPES[name]!;
  const out: JsonObject = {};
  const extra: JsonObject = {};
  for (const key of Object.keys(object)) DECODE_MEMBERS[shape.route[key] ?? UNLISTED[String(shape.open)]!]!(out, extra, key, object[key], shape, plan?.f?.[key]);
  const decoded = decodeAttachExtra(out, extra, shape.keep);
  if (shape.secret !== undefined) Object.defineProperty(decoded, INSPECT, { value(this: object) { return shown(this, shape.secret!, [], shape.pairs!); }, configurable: true });
  return decoded;
}

function decodeSum(value: unknown, _name: string, plan: Plan): JsonObject {
  return decodeStruct(value, plan!.v!, plan);
}

function decodeList(value: unknown, of: Ref, plan: Plan): unknown[] {
  return (value as unknown[]).map((item, index) => materialize(item, of, plan?.i?.[index]));
}

function decodeMap(value: unknown, of: Ref, plan: Plan): JsonObject {
  return Object.fromEntries(Object.entries(value as JsonObject).map(([key, item]) => [key, materialize(item, of, plan?.m?.[key])]));
}

const DECODE_WALKS = { s: decodeStruct, u: decodeSum, l: decodeList, m: decodeMap };

/** The type of an operation's answer. */
function answerOf(operation: string): Ref {
  return OPERATIONS[operation]!;
}

// ---- envelopes and errors -------------------------------------------------------------------------------------------

/** The data of a response envelope, or its error: the typed error of its code with Rust's message verbatim. */
export function openEnvelope(text: string | null, session?: Session): unknown {
  const native = loadNative();
  return openText(text, (raw) => native.ish_ffi_envelope_normalize(raw) as string | null, parseJson, session === undefined ? undefined : (details) => session.causeOf(details));
}

/**
 * A host error as Rust's failure report, of what this SDK holds: its text (`message`, left out when it cannot be read), its class name
 * (`fallback`), and a typed ISH error's code and details. Details that cannot be written are left out, which Rust is told: the request is
 * always answered. Rust names an error without a message and reads the details.
 */
export function report(error: unknown): string {
  const known = error instanceof IshError ? error : undefined;
  const read = (part: () => string | undefined) => { try { return part(); } catch { return undefined; } }; // each on its own: what cannot be read is left out
  const message = read(() => (error instanceof Error ? error.message : String(error))), fallback = read(() => Object(error).constructor?.name);
  const build = (details: unknown, details_unwritable?: boolean) => {
    return encode((openEnvelope(loadNative().ish_ffi_union_variant("HostFailureReport", encode({ message, fallback, code: known?.code, details, details_unwritable })) as string | null) as { report: object }).report);
  };
  try {
    return build(known?.rawDetails);
  } catch {
    return build(undefined, true);
  }
}

/** An error nobody waits for (a release, a notice, debug text) is Rust's to report. */
export function unheard(error: unknown): void {
  let native: Native;
  try {
    native = loadNative();
  } catch {
    return; // not loaded: every call that needs the library raises the load failure
  }
  native.ish_ffi_union_variant("HostUnheard", report(error));
}

/** A drained item whose serving failed outside `serve`'s own `try`: a request is failed by its id, so that the wait for it ends with that
 * error; the warning is only for what stands for no request (or could not be failed). */
function unserved(host: Host, item: Item | undefined, error: unknown, session = host.sessions.get(item?.session as number)): void {
  try { if (Number(item?.id) && session !== undefined) return host.fail(session, item!.id as Id, error); } catch (second) { unheard(second); }
  unheard(error);
}

/** Runs a cancel callback; the failure of an asynchronous one is a warning. */
const heard = (callback: () => unknown): void => void Promise.resolve(callback()).catch(unheard);

/** Rust's answer for the JSON `value` under `unionName` (`ish_ffi_union_variant`): the variant it belongs to and what the union adds. */
export function unionAnswer(native: Native, unionName: string, value: unknown): { variant: string; milliseconds: number } {
  return openEnvelope(native.ish_ffi_union_variant(unionName, encode(value)) as string | null) as { variant: string; milliseconds: number };
}

function hostAccepted(native: Native, kind: string, status: number): boolean {
  return (openEnvelope(native.ish_ffi_union_variant("HostStatus:" + kind, encode(status)) as string | null) as { accepted: boolean }).accepted;
}

/** Raises Rust's error for a completion status that refuses the chunk or the start of a call. */
function checkStatus(native: Native, kind: string, status: number): void {
  const { failure } = openEnvelope(native.ish_ffi_union_variant("HostStatus:" + kind, encode(status)) as string | null) as { failure?: Parameters<typeof fromEnvelope>[0] };
  if (failure !== undefined) throw fromEnvelope(failure);
}

// ---- the process: one library, one pump ----------------------------------------------------------------

/** Releases the Rust token of a Cancellation that is collected without having been released. */
function listenerCommand<T>(native: Native, action: string, fields: JsonObject): T {
  return openEnvelope(native.ish_ffi_union_variant("HostListeners", encode({ action, ...fields })) as string | null) as T;
}
const tokenFinalizer = new FinalizationRegistry<{ native: Native; id: Id; listeners: Id }>(({ native, id, listeners }) => {
  try {
    listenerCommand(native, "dispose", { id: listeners });
    native.ish_ffi_cancellation_token_release(id);
  } catch (error) {
    unheard(error); // a finalizer never raises
  }
});

/**
 * A cancellation token: a call (and every handler of it) observes it; `cancel()` fires once and is idempotent. The state is Rust's:
 * the Cancellation owns one Rust token (`cancel()` cancels it, `isCancelled()` reads it), a call given the Cancellation runs under
 * that token, and the token is released when the Cancellation is collected. The Cancellation a handler receives owns the token of
 * its request and also reads the token of its call, so a handler that polls it sees a cancel delivered while it runs.
 */
export class Cancellation {
  private readonly native: Native = loadNative();
  private token: Id = this.native.ish_ffi_cancellation_token_create() as Id;
  private listeners: Id;
  private callbacks = new Map<Id, () => void>();

  constructor() {
    this.listeners = listenerCommand<{ id: Id }>(this.native, "new", { token: this.token }).id;
    tokenFinalizer.register(this, { native: this.native, id: this.token, listeners: this.listeners }, this);
  }

  /** Fires the cancellation; every registered callback runs once. Idempotent. */
  cancel(): void {
    this.fire(heard);
  }

  /** Cancels the token and gives each callback registered on it to `run`. */
  private fire(run: (callback: () => void) => void): void {
    const { subscriptions } = listenerCommand<{ subscriptions: Id[] }>(this.native, "cancel", { id: this.listeners });
    // taken out before any runs: a callback that unsubscribes a later one changes nothing that already fires
    const fired = subscriptions.map((id) => {
      const callback = this.callbacks.get(id)!;
      this.callbacks.delete(id);
      return callback;
    });
    for (const callback of fired) run(callback);
  }

  /** Whether the cancellation fired (Rust's token state). */
  isCancelled(): boolean {
    return (this.native.ish_ffi_cancellation_token_is_cancelled_id(this.token) as number) === 1;
  }

  /** Runs `cb` when cancelled (at once when already cancelled); returns an unsubscribe function. */
  onCancel(cb: () => void): () => void {
    const { subscription } = listenerCommand<{ subscription: Id | null }>(this.native, "add", { id: this.listeners });
    if (subscription === null) { heard(cb); return () => undefined; }
    this.callbacks.set(subscription, cb);
    return () => {
      listenerCommand(this.native, "remove", { id: this.listeners, subscription });
      this.callbacks.delete(subscription);
    };
  }

  /**
   * Waits until cancelled or `timeout` seconds pass (no timeout: the longest wait); returns whether it was cancelled. Rust decides how
   * long the wait lasts (`ish_ffi_union_variant("WaitTimeout", ..)`): a negative or non-finite timeout is its invalid_argument and a
   * timeout beyond the longest delay a host timer accepts waits that long.
   */
  async wait(timeout?: number): Promise<boolean> {
    const limit = unionAnswer(loadNative(), "WaitTimeout", timeout);
    if (this.isCancelled()) return true;
    return new Promise<boolean>((resolve) => {
      // A referenced timer keeps the process alive while the wait is pending, as a blocking wait does in every other SDK.
      const timer = setTimeout(() => settle(this.isCancelled()), limit.milliseconds);
      let unsubscribe = (): void => undefined;
      const settle = (fired: boolean): void => {
        clearTimeout(timer);
        unsubscribe();
        resolve(fired);
      };
      unsubscribe = this.onCancel(() => settle(true)); // runs at once when the call was cancelled since the read above
    });
  }
}

/** What the C ABI reads as no token. */
const NO_TOKEN: Id = 0;

/** The Rust token a call runs under: the Cancellation's own, or 0 (no token) when the caller gave none. */
export function tokenIdOf(cancellation: Cancellation | undefined): Id {
  return (cancellation as unknown as { token: Id } | undefined)?.token ?? NO_TOKEN;
}

/** The Cancellation of one handler request: its own Rust token, and the token of its call as the parent it also reads. */
export function requestCancellation(callToken: Id | undefined): Cancellation {
  const cancellation = new Cancellation();
  if (callToken !== undefined) {
    const state = cancellation as unknown as { native: Native; token: Id; listeners: Id };
    const child = (openEnvelope(state.native.ish_ffi_union_variant("ChildToken", String(callToken)) as string | null) as { id: Id }).id;
    releaseCancellation(cancellation);
    state.token = child;
    state.listeners = listenerCommand<{ id: Id }>(state.native, "new", { token: child }).id;
    tokenFinalizer.register(cancellation, { native: state.native, id: child, listeners: state.listeners }, cancellation);
  }
  return cancellation;
}

/** Releases the Rust token of a Cancellation now, its cell included. */
export function releaseCancellation(cancellation: Cancellation): void {
  const { native, token, listeners } = cancellation as unknown as { native: Native; token: Id; listeners: Id };
  tokenFinalizer.unregister(cancellation);
  listenerCommand(native, "dispose", { id: listeners });
  native.ish_ffi_cancellation_token_release(token);
}

/** A native id (a request, a token): a number, or a bigint beyond 2^53. */
export type Id = number | bigint;

/** Whether a handler's answer is a promise: a value only an asynchronous call can wait for. */
const isThenable = (value: unknown): boolean => types.isPromise(value);

/** What a route does with one request: a value now, or a later value only an asynchronous call can wait for. */
export class Work {
  /** `started`: the function ran already, and what it still does (its promise) goes on whether or not Rust waits for it. */
  private constructor(readonly value: unknown, readonly later: (() => Promise<unknown>) | undefined, readonly started: boolean) {}

  /** A value now; a promise (an asynchronous function's answer) is a later value, which a blocking call refuses. */
  static ready(value: unknown): Work {
    if (!isThenable(value)) return new Work(value, undefined, true);
    const later = Promise.resolve(value);
    later.catch(() => undefined); // a refused request awaits it no more: its failure is nobody's
    return new Work(undefined, () => later, true);
  }

  static deferred(later: () => Promise<unknown>): Work {
    return new Work(undefined, later, false);
  }

  /** Whether nothing of the function runs or will run: Rust's answer for a request that `accepted` it or not. */
  dropped(native: Native, accepted: boolean): boolean {
    return hostAwait(native, ["placed", accepted, this.started]) === "drop";
  }
}

/** A typed function of the application as the body of a handler: the request is read as `asked`, the answer (a promise's too) is sent as `answered`. */
export function typedFunction<A, R>(run: (request: A) => R | Promise<R>, asked: Ref, answered: boolean): (name: string, args: unknown) => unknown {
  const send = (answer: unknown): unknown => (answered ? (answer ?? null) : null);
  return (_name, args) => {
    const answer = run(decodeShape(args, asked) as A);
    return isThenable(answer) ? Promise.resolve(answer).then(send) : send(answer);
  };
}

/** Puts the handler of a function that was given into the table, under its callback name; `names` lists what Rust selected, one for each function. */
export function serveGiven<F>(handlers: Handlers, name: string, run: F | undefined, handler: (run: F) => Routable, owner?: object, names?: string[]): void {
  const plan = openEnvelope(loadNative().ish_ffi_union_variant("HostBindings", JSON.stringify([markUndeclared({ name, given: run != null }, owner)])) as string | null) as { bindings: { name: string }[] };
  for (const binding of plan.bindings) {
    handlers[binding.name] = handler(run as F);
    names?.push(binding.name);
  }
}

/** One request of Rust to the host. */
export interface Ctx { name: string; args: unknown; cancellation: Cancellation; id: Id; core: Core }
/** Serves one request under the callback name `name` (the table or selector route that chose the handler gives it). */
export type Route = (ctx: Ctx, name: string) => Work;

/** The index, in `names` followed by the fallback, of the handler Rust chooses for `name`; Rust's error when there is none. */
function dispatched(native: Native, name: string, names: string[], fallback: boolean): number {
  const choice = openEnvelope(native.ish_ffi_union_variant("HostDispatch", encode({ name, names, fallback })) as string | null) as { index: number; failure?: Parameters<typeof fromEnvelope>[0] };
  if (choice.failure !== undefined) throw fromEnvelope(choice.failure);
  return choice.index;
}

/** The handlers of one call, or of a retained session, by callback name; and what ends it. */
export class Session {
  readonly id: number;
  readonly pending = new Map<string, Cancellation>();
  private readonly kept = new Map<string, unknown>();
  done: ((text: string) => void) | undefined;
  /** The Rust token the call runs under (0: none); the Cancellation of each of its requests reads it too. */
  callToken: Id | undefined;

  constructor(readonly core: Core, readonly routes: Map<string, Route>, readonly fallback: Route | undefined, readonly closed: string[]) {
    this.id = Number(core.native.ish_ffi_session_id()); // Rust's, so no other environment of the process gives one of its own
  }

  /** Starts one request: its cancellation primitive and the route's answer. */
  work(name: string, args: unknown, id: Id): Work {
    const cancellation = requestCancellation(this.callToken);
    this.pending.set(String(id), cancellation);
    const index = dispatched(this.core.native, name, [...this.routes.keys()], this.fallback !== undefined);
    return [...this.routes.values(), this.fallback!][index]!({ name, args, cancellation, id, core: this.core }, name);
  }

  private cause(action: string, id?: Id): JsonObject {
    return openEnvelope(this.core.native.ish_ffi_union_variant("HostCauses", encode({ action, session: this.id, id: id === undefined ? undefined : String(id) })) as string | null) as JsonObject;
  }

  /** The host error named by an error envelope. */
  causeOf(details: JsonObject): unknown {
    const id = (openEnvelope(this.core.native.ish_ffi_union_variant("WireSelectedId:callback_id", encode(details)) as string | null) as { key: Id | null }).key;
    if (id === null) return undefined;
    const state = this.cause("take", id);
    const source = { true: this.core.host.failures, false: this.kept }[String(state.remove) as "true" | "false"];
    const error = state.found ? source.get(String(id)) : undefined;
    if (state.remove) this.core.host.failures.delete(String(id));
    return error;
  }

  keep(id: Id, error: unknown): void {
    this.cause("keep", id);
    this.core.host.failures.set(String(id), error);
  }

  drop(id: Id): void {
    if (this.cause("drop", id).remove) this.core.host.failures.delete(String(id));
  }

  /** Ends a request's cancellation token. */
  settle(id: Id): void {
    const cancellation = this.pending.get(String(id));
    this.pending.delete(String(id));
    // only the id goes now: whoever keeps the Cancellation still reads and cancels it, and its collection disposes the rest
    cancellation !== undefined && this.core.native.ish_ffi_cancellation_token_release(tokenIdOf(cancellation));
  }

  /** Retains the causes a finished stream can still report. */
  retire(): void {
    for (const id of this.cause("retire").retired as string[]) {
      this.kept.set(id, this.core.host.failures.get(id));
      this.core.host.failures.delete(id);
    }
  }

  /** Does what Rust says follows an outcome of this session's stream. */
  follow(outcome: string): void {
    const cleanup = openEnvelope(loadNative().ish_ffi_union_variant("StreamDisposition", encode(outcome)) as string | null) as { end_session: boolean; drop_causes: boolean };
    if (cleanup.end_session) this.retire();
    if (cleanup.drop_causes) this.forget();
  }

  /** Releases this session's causes. */
  forget(): void {
    for (const id of this.cause("forget").removed as string[]) {
      this.kept.delete(id);
      this.core.host.failures.delete(id);
    }
  }
}

/** Every session of the process by the id Rust holds as user_data, and the keep-alive of the event loop. */
export class Host {
  readonly sessions = new Map<number, Session>();
  /** The host errors of failed callbacks by callback id, until the call that served them ends. */
  readonly failures = new Map<string, unknown>();
  /** What the sessions name as their callback: Rust's own, called only when their pump is gone with this environment. */
  readonly notify: unknown;
  /**
   * The pump every session is routed to. Node serves callbacks on one thread only while it is free, so the notifications queue here:
   * a blocked thread takes them with those of its own pump, and Rust wakes a free one through Node-API. No thread of Rust ever runs a
   * JavaScript callback, so an environment that ends (a worker thread) has none left in it; Node releases the pump with it.
   */
  readonly shared: unknown;
  private waiting = 0;
  /** What waits for a started call now; it is kept reachable meanwhile. */
  private readonly held = new Set<object>();
  private keeper: MessagePort | undefined;

  constructor(readonly native: Native) {
    const node = nodeSide();
    this.notify = node.notify;
    this.shared = native.ish_ffi_pump_create();
    checkStatus(native, "spawn", Number(node.watch(Number(this.shared), () => this.drain())));
  }

  route(session: Session): void {
    this.native.ish_ffi_pump_route(this.shared, this.notify, session.id);
    hostRouting(this.native, { action: "route", loop: EVENT_LOOP, session: session.id, names: [...session.routes.keys()], fallback: session.fallback !== undefined });
  }

  unroute(session: Session): void {
    hostRouting(this.native, { action: "unroute", loop: EVENT_LOOP, session: session.id });
    this.native.ish_ffi_pump_route(0, this.notify, session.id);
  }

  /** Takes what the sessions were sent while this thread was free. */
  private drain(): void {
    const next = (): string | null => this.native.ish_ffi_pump_next(0, this.shared) as string | null;
    for (let text = next(); text !== null; text = next()) { let item: Item | undefined; try { item = decode(text) as Item; this.take(item.id as Id, item.name as string, item.args as string, item.session as number); } catch (error) { unserved(this, item, error); } } // the rest of the queue is still taken
  }

  /** Keeps the event loop alive while `owner` waits for a started call, and `owner` reachable: what a pump or a session waits for is
   * otherwise referenced only from itself once its stream is closed, and a collection would take the wait with it. */
  hold(owner: object, on: boolean): void {
    on ? this.held.add(owner) : this.held.delete(owner);
    this.waiting = this.held.size;
    this.keeper ??= new MessageChannel().port1.on("message", () => undefined);
    this.waiting > 0 ? this.keeper.ref() : this.keeper.unref();
  }

  /** One notification of the pump: that of a session that has ended is dropped. */
  private take(id: Id, name: string, args: string, user: number): void {
    const session = this.sessions.get(user);
    session !== undefined && this.deliver(session, id, name, args, false);
  }

  /** One notification of a session: a notice (id 0) runs on a later turn of the event loop, a request is served. */
  deliver(session: Session, id: Id, name: string, args: string, needed: boolean, immediate?: boolean): void {
    const { kind } = openEnvelope(this.native.ish_ffi_union_variant("HostNotify", JSON.stringify({ id: String(id), name, closed: session.closed })) as string | null) as { kind: string };
    if (kind === "request") serve(this, session, id, name, args, needed);
    else if (immediate) this.notice(session, kind, args);
    else setImmediate(() => this.notice(session, kind, args));
  }

  /** The reserved notices (id 0): none of them runs a handler. */
  notice(session: Session, name: string, args: string): void {
    try {
      NOTICES[name]?.(this, session, name, args);
    } catch (error) {
      unheard(error); // a notice has no caller its failure could reach
    }
  }

  /** Ends a retained session: it is released and its closed hook runs. */
  release(session: Session): void {
    this.unroute(session);
    this.sessions.delete(session.id);
    session.forget();
  }

  complete(id: Id, value: unknown): void {
    this.native.ish_ffi_callback_complete(id, encode(value ?? null));
  }

  /**
   * Fails the request with the error's report. The error object is kept (the cause of the call's error that names the request) only while
   * Rust may name it: Rust's answer says so (0), and any other answer (a failure its requester answers itself, a request that already
   * ended) drops it.
   */
  fail(session: Session, id: Id, error: unknown): void {
    session.keep(id, error);
    if (!hostAccepted(this.native, "failure", this.native.ish_ffi_callback_fail(id, report(error)) as number)) session.drop(id);
  }
}

/** The reserved notices by name; any other name is the closed notice of a retained session. */
const NOTICES: { [name: string]: ((host: Host, session: Session, name: string, args: string) => void) | undefined } = {
  cancel: (host, session, _name, args) => session.pending.get(String((unionAnswer(host.native, "WireSelectedId:id", decode(args) as JsonObject) as unknown as { key: Id }).key))?.["fire"]((callback) => { new Promise((done) => done(callback())).catch(unheard); }), // each callback's failure is a warning
  done: (_host, session, _name, args) => session.done?.(args),
  closed: (host, session) => host.release(session),
};

let shared: Host | undefined;

/** The process's host over the native library, loaded on first use. */
export function hostFor(): Host {
  const native = loadNative();
  return (shared ??= new Host(native));
}

/** The number Rust knows this thread's event loop by: every worker thread has a loop, and a copy of this module, of its own. */
const EVENT_LOOP = threadId + 1;

/**
 * One request served, on the event loop or (`inline`) on the calling thread of a blocking call. A value that is ready is answered at once (a
 * blocking call that has already ended leaves no event-loop turn to run a later step); only a promise is awaited.
 */
function serve(host: Host, session: Session, id: Id, name: string, argsText: string, inline: boolean): void {
  const end = (): void => session.settle(id);
  try {
    const work = session.work(name, decode(argsText), id);
    const mode = hostAwait(host.native, ["settle", work.later !== undefined, !inline, false, false]);
    if (mode === "direct") {
      host.complete(id, work.value);
      return end();
    }
    (mode === "reject" ? refuseLater : awaitLater)(host, session, id, work, end);
  } catch (error) {
    host.fail(session, id, error);
    end();
  }
}

/** Rust's choice of how a host awaitable is served, from the facts of this thread. */
function hostAwait(native: Native, facts: unknown[]): string {
  return (unionAnswer(native, "HostAwait", facts) as unknown as { mode: string }).mode;
}

/** A later answer of a request served inline is rejected, Rust words the error; a function that runs already keeps its Cancellation until its
 * promise ends: the request's __ish_cancel notice is still to come. */
function refuseLater(host: Host, _session: Session, id: Id, work: Work, end: () => void): void {
  host.native.ish_ffi_callback_reject_async(id);
  work.dropped(host.native, false) ? end() : work.later!().then(end, end);
}

/** Rust refuses a later answer, now or later, when a blocking operation holds this thread and cannot end without it. A request that is over
 * (refused, cancelled, timed out) starts no function, but one that runs already keeps its Cancellation until it ends: the request's
 * __ish_cancel notice is still to come, and Rust ignores the late answer. */
function awaitLater(host: Host, session: Session, id: Id, work: Work, end: () => void): void {
  if (work.dropped(host.native, hostAccepted(host.native, "placed", host.native.ish_ffi_callback_on_loop(id, EVENT_LOOP) as number))) return end();
  work.later!().then((value) => host.complete(id, value)).catch((error: unknown) => host.fail(session, id, error)).finally(end);
}

// ---- the process core -----------------------------------------------------------------------------------------------

function hostRouting(native: Native, command: JsonObject): JsonObject {
  return openEnvelope(native.ish_ffi_union_variant("HostRouting", encode(command)) as string | null) as JsonObject;
}

/** What every class of the process shares: the loaded library, the host and the retained sessions. There is no client. */
export class Core {
  readonly host: Host;
  readonly native: Native;

  constructor() {
    this.host = hostFor();
    this.native = this.host.native;
    this.native.ish_ffi_thread_loop(EVENT_LOOP);
  }

  /**
   * A blocking operation: a plain native call when no session of the process can ask this thread for anything while it blocks;
   * otherwise a pump, which serves the call's callbacks and those of every routed session on this thread. Node runs the host on one
   * thread, and an operation may reach a routed session (a storage connector, a fleet, an HTTP server, a run on the event loop) through
   * any object, not only through a handle its request names.
   */
  call(operation: string, request: unknown, cancellation?: Cancellation, causeSession?: Session): unknown {
    const payload = encode(request);
    const plain = hostRouting(this.native, { action: "mode", loop: EVENT_LOOP, cancellable: cancellation !== undefined }).plain;
    return plain ? openEnvelope(this.native.ish_ffi_call(operation, payload), causeSession) : this.runBlocking(this.operationCall(operation, payload), cancellation, causeSession);
  }

  /** A blocking command of a handle in which Rust itself calls an operation: made as a blocking operation is. */
  command(action: string, id: number): unknown {
    const plain = hostRouting(this.native, { action: "mode", loop: EVENT_LOOP, cancellable: false }).plain;
    return plain ? openEnvelope(hostHandle(action, { id }) as string) : this.runBlocking(handleCall(action, id), undefined);
  }

  /** An asynchronous operation: the call runs on a Rust thread and the event loop stays free. */
  callAsync(operation: string, request: unknown, cancellation?: Cancellation, causeSession?: Session): Promise<unknown> {
    return this.runAsync(this.operationCall(operation, encode(request)), cancellation, causeSession);
  }

  private operationCall(operation: string, payload: string): Call {
    return { entry: "ish_ffi_call", payload: callEnvelope(operation, payload), session: new Session(this, new Map(), undefined, []), mask: 0, events: false };
  }

  /** Runs a call to its end on this thread, serving its callbacks as they come. */
  runBlocking(call: Call, cancellation: Cancellation | undefined, causeSession?: Session): unknown {
    const token = tokenIdOf(cancellation);
    call.session.callToken = token;
    const pumped = new StreamPump(this, call, token); // one that cannot be spawned releases itself, and its session has raised nothing
    try {
      return openEnvelope(pumped.finish() ?? null, causeSession ?? call.session);
    } finally {
      pumped.release();
      call.session.forget();
    }
  }

  /** Runs a call on a Rust thread; its callbacks are served on the event loop. */
  async runAsync(call: Call, cancellation: Cancellation | undefined, causeSession?: Session): Promise<unknown> {
    const token = tokenIdOf(cancellation);
    call.session.callToken = token;
    try {
      return openEnvelope(await spawn(this, call, token), causeSession ?? call.session);
    } finally {
      call.session.forget();
    }
  }

  /** Opens a retained session: the entry point answers at once and the session lives, routed, until its closed notice. */
  openRetained(open: string, payload: string, session: Session): unknown {
    this.host.sessions.set(session.id, session);
    try {
      // Routed first: a request made while the open still runs queues for the thread that serves the session.
      this.host.route(session);
      const data = openEnvelope(this.native[open]!(payload, this.host.notify, session.id, 0), session);
      unionAnswer(this.native, "OpenedHandle", data); // an answer without a handle retains nothing
      return data;
    } catch (error) {
      this.host.unroute(session);
      this.host.sessions.delete(session.id);
      throw error;
    }
  }
}

let processCore: Core | undefined;

/** The process's core: the native library is located, loaded and ABI-checked on first use (`ISH_NATIVE_LIBRARY` or the packaged library). */
export function core(): Core {
  return (processCore ??= new Core());
}

export function callOp(operation: string, request: unknown, cancellation?: Cancellation, session?: Session): unknown {
  return decodeShape(core().call(operation, request, cancellation, session), answerOf(operation));
}

export async function callOpAsync(operation: string, request: unknown, cancellation?: Cancellation, session?: Session): Promise<unknown> {
  return decodeShape(await core().callAsync(operation, request, cancellation, session), answerOf(operation));
}

export function callWithHandlers(operation: string, request: object, handlers: Handlers, cancellation: Cancellation | undefined, names?: readonly string[]): unknown {
  return decodeShape(core().runBlocking(handlersCall(core(), operation, request, handlers, names), cancellation), answerOf(operation));
}

export async function callWithHandlersAsync(operation: string, request: object, handlers: Handlers, cancellation: Cancellation | undefined, names?: readonly string[]): Promise<unknown> {
  return decodeShape(await core().runAsync(handlersCall(core(), operation, request, handlers, names), cancellation), answerOf(operation));
}

export function callEntry(entry: string, payload: object, handlers: Handlers, fallback: Routable | undefined, cancellation: Cancellation | undefined): unknown {
  return core().runBlocking(makeCall(core(), entry, payload, handlers, fallback, 0, false), cancellation);
}

export async function callEntryAsync(entry: string, payload: object, handlers: Handlers, fallback: Routable | undefined, cancellation: Cancellation | undefined): Promise<unknown> {
  return core().runAsync(makeCall(core(), entry, payload, handlers, fallback, 0, false), cancellation);
}

export function retain(open: string, payload: object, session: Session): { handle: string; [key: string]: unknown } {
  return core().openRetained(open, encode(payload), session) as { handle: string; [key: string]: unknown };
}

/** Opens the functions of an agent for the sessions of one call and answers their handle; they are served until Rust's closed notice. */
export function openAgentHost(open: string, closed: string, handlers: Handlers, mask: number, request: unknown): string {
  unionAnswer(core().native, "HostPreflight", request);
  return handleOf(retain(open, { handlers: mask }, new Session(core(), routesOf(handlers), undefined, [closed])).handle);
}

/** A call: its entry point, its payload, the handlers it serves and the callback kinds it announces. */
export interface Call { entry: string; payload: string; session: Session; mask: number; events: boolean }

/** A call Rust refuses to start leaves no route behind. */
function spawned(core: Core, session: Session, status: number): void {
  try {
    checkStatus(core.native, "spawn", status);
  } catch (error) {
    core.host.unroute(session);
    core.host.sessions.delete(session.id);
    throw error;
  }
}

/** Starts a call on a Rust thread: a call Rust refuses to start throws here; the promise is its response envelope. */
export function spawn(core: Core, call: Call, tokenId: Id): Promise<string> {
  let answer: (text: string) => void = () => undefined;
  const done = new Promise<string>((resolve) => (answer = resolve));
  // Every call is routed, and before it starts: a blocking operation made while it runs takes its requests, and a wake-up of this thread
  // tells of its end.
  core.host.route(call.session);
  core.host.sessions.set(call.session.id, call.session);
  call.session.done = (text) => {
    core.host.unroute(call.session);
    core.host.sessions.delete(call.session.id);
    core.host.hold(call.session, false);
    answer(text);
  };
  const status = core.native.ish_ffi_spawn_completion(call.entry, call.payload, null, core.host.notify, call.session.id, tokenId, 0, call.mask) as number;
  spawned(core, call.session, status);
  core.host.hold(call.session, true);
  return done;
}

interface Item { id?: Id; name?: string; args?: string; event?: string; routed?: boolean; needed?: boolean; session?: number; call?: number }

/** Whether the item is the final notice of a call spawned on the pump (its response envelope is `args`). */
function finalNotice(item: Item): boolean {
  return !item.routed && (openEnvelope(loadNative().ish_ffi_union_variant("HostNotify", encode({ id: item.id, name: item.name, closed: [] })) as string | null) as { kind: string }).kind === "done";
}

/** Serves one item a blocked thread took: a notification of its own call, or of a routed session (one that ended since is dropped). */
function serveItem(core: Core, call: Call, item: Item): void {
  const session = item.routed ? core.host.sessions.get(item.session as number) : call.session;
  session !== undefined && answerItem(core.host, session, item);
}

/** A request of the call, or one Rust marks as needed, answers at once or is rejected; another answers when it can, as on the event loop. */
function answerItem(host: Host, session: Session, item: Item): void {
  const id = item.id as Id;
  const name = item.name as string;
  const args = item.args as string;
  // A needed request must be answered before the blocked call can finish.
  host.deliver(session, id, name, args, !item.routed || item.needed!, true);
}

/** Releases the pump of a blocking run or stream that is collected without having been released. */
const pumpFinalizer = new FinalizationRegistry<{ native: Native; id: unknown }>(({ native, id }) => {
  try {
    native.ish_ffi_pump_release(id);
  } catch (error) {
    unheard(error); // a finalizer never raises
  }
});

/**
 * The pump of one blocking run: a call that serves host callbacks, or an agent run consumed by pulls. Node runs the host on one thread, so while a pull blocks the host
 * answers every callback of the run from this pump: the run and each `agent.stream.advance` it is pulled with run on Rust
 * threads, and what they notify (a request of the host, a notice) queues here until the blocked thread takes it. It lives
 * from the first pull until the end of the run, so a callback that comes between two pulls is not lost.
 */
export class StreamPump {
  private readonly id: unknown;
  private readonly runCall: number;
  /** The asynchronous waits by the number of the call they wait for, and what ends the pump once they are over. */
  private readonly waiting = new Map<number, (envelope: string) => void>();
  private watched = false;
  private ended?: Promise<string | undefined>;

  constructor(private readonly core: Core, private readonly call: Call, tokenId: Id) {
    const native = core.native;
    this.id = native.ish_ffi_pump_create();
    try {
      const { status, call: runCall } = unionAnswer(native, "HostPumpSpawn", { pump: Number(this.id), entry: call.entry, payload: call.payload, token: tokenId, handlers: callMask(call.mask, false) }) as unknown as { status: number; call: number };
      spawned(core, call.session, status);
      this.runCall = runCall;
    } catch (error) {
      native.ish_ffi_pump_release(this.id);
      throw error;
    }
    pumpFinalizer.register(this, { native, id: this.id }, this);
  }

  /** The next item of the pump or of the process's routed sessions, blocking until there is one. */
  private next(): Item {
    const text = this.core.native.ish_ffi_pump_next(this.id, this.core.host.shared) as string | null;
    return text === null ? (openEnvelope(null) as never) : (decode(text) as Item);
  }

  private serve(item: Item): void {
    if (!finalNotice(item)) return serveItem(this.core, this.call, item);
    this.waiting.get(item.call as number)?.(item.args as string);
  }

  /** Serves what the pump holds, without blocking. */
  private drain(): void {
    const next = (): string | null => this.core.native.ish_ffi_pump_next(0, this.id) as string | null;
    for (let text = next(); text !== null; text = next()) { let item: Item | undefined; try { this.serve((item = decode(text) as Item)); } catch (error) { unserved(this.core.host, item, error, item?.routed ? undefined : this.call.session); } }
  }

  /** Has the event loop drain the pump whenever it holds something: from then on the thread need not block on it. */
  private watch(): void {
    if (this.watched) return;
    const pump = new WeakRef(this);
    checkStatus(this.core.native, "spawn", Number(nodeSide().watch(Number(this.id), () => pump.deref()?.drain())));
    this.watched = true;
  }

  /** The envelope of spawned call `call`, served from the event loop, which is kept alive meanwhile (and this pump with it). */
  private async answered(call: number): Promise<string | undefined> {
    const now = this.pump("await", call);
    try {
      if (now.done !== undefined || now.released) return now.done;
      this.watch();
      this.core.host.hold(this, true);
      return await new Promise<string>((resolve) => {
        this.waiting.set(call, resolve);
        setImmediate(() => this.drain());
      });
    } finally {
      this.waiting.delete(call);
      this.core.host.hold(this, this.waiting.size > 0);
      this.pump("got", call);
    }
  }

  /** Spawns one call on the pump and returns its call number. */
  private spawnCall(entry: string, payload: string, cancellation: Cancellation | undefined, blocking: boolean): number {
    // Rust is told that this thread waits for the call: a wait that could only end on this thread is then refused.
    const { status, call } = unionAnswer(this.core.native, "HostPumpSpawn", { pump: Number(this.id), entry, payload, token: tokenIdOf(cancellation), handlers: callMask(0, !blocking) }) as unknown as { status: number; call: number };
    spawned(this.core, this.call.session, status);
    return call;
  }

  take(operation: string, request: object, cancellation?: Cancellation): unknown { return this.pull({ entry: "ish_ffi_call", payload: callEnvelope(operation, encode(request)) }, cancellation); }

  /** One call of the stream, answered by its own final notice (matched by its call number); the answer is not yet decoded. A release made by a
   * handler served meanwhile is done by Rust once this wait is over. */
  pull(pull: Pick<Call, "entry" | "payload">, cancellation?: Cancellation): unknown {
    const call = this.spawnCall(pull.entry, pull.payload, cancellation, true);
    try {
      let wait = this.pump("await", call);
      for (; wait.done === undefined; wait = this.pump("await", call)) this.serve(this.next());
      return openEnvelope(wait.done, this.call.session);
    } finally {
      this.pump("got", call);
    }
  }

  /** `take` without blocking the thread. */
  async takeAsync(operation: string, request: object, cancellation?: Cancellation): Promise<unknown> {
    return openEnvelope((await this.answered(this.spawnCall("ish_ffi_call", callEnvelope(operation, encode(request)), cancellation, false))) ?? null, this.call.session);
  }

  /** `pull` without blocking the thread. */
  async pullAsync(pull: Call, cancellation?: Cancellation): Promise<unknown> {
    return openEnvelope((await this.answered(this.spawnCall(pull.entry, pull.payload, cancellation, false))) ?? null, this.call.session);
  }

  /** What Rust keeps about the pump: its run's response envelope once that was taken, and whether nothing more will come. */
  private pump(action: string, call?: number): { done?: string; released?: boolean } {
    return unionAnswer(this.core.native, "HostPump", { action, pump: Number(this.id), call }) as unknown as { done?: string; released?: boolean };
  }

  /** `finish` without blocking the thread. */
  /** A pull that reached the end and `result` may both finish one stream: they share the one wait for the run's end. */
  async finishAsync(): Promise<void> { if (!this.ended) this.ended = this.answered(this.runCall); await this.ended; }

  /** The run's response envelope, once the run has ended; none once a handler served meanwhile released the pump. */
  finish(): string | undefined {
    let run = this.pump("run");
    for (; run.done === undefined && !run.released; run = this.pump("run")) this.serve(this.next());
    return run.done;
  }

  /** Ends the pump; Rust waits with that for the asynchronous waits left on it. What it still holds for a retained session goes back to that session. */
  release(): void {
    pumpFinalizer.unregister(this);
    this.pump("release");
  }
}

/**
 * The pulls of one stream. Each names in `after` the last event handed out, which is what Rust needs to answer the event behind it (and the same
 * event again after a pull that was cancelled). Asynchronous pulls run one at a time, in the order they were made.
 */
export function streamCursor(action: string, fields: JsonObject): JsonObject {
  return openEnvelope(loadNative().ish_ffi_union_variant("HostStream", encode({ action, ...fields })) as string | null) as JsonObject;
}

/** A close or a stream's follow whose failure has no caller (a loop was left, or another error is on its way): Rust reports it. */
export function closeLeft(close: () => void): void {
  try { close(); } catch (error) { unheard(error); }
}

/** The asynchronous counterpart of `closeLeft`. */
export async function closeLeftAsync(close: () => Promise<void>): Promise<void> {
  try { await close(); } catch (error) { unheard(error); }
}

export class Pulls {
  constructor(private readonly operation: string, private readonly stream: () => string, private readonly cell: () => number) {}

  /** A pull as one call: Rust waits for its turn (a `ticket`), asks for the event behind the last one and receives it. */
  private call(fields: JsonObject, iterating: boolean): Call {
    // A pull of a loop names the handle: its failure closes it.
    return hostCall({ stream: this.stream(), operation: this.operation, ...fields, ...(iterating ? { cell: this.cell() } : {}) });
  }

  /** The event of an answer. A loop whose event cannot be decoded raises that error; Rust closes its stream. */
  private event(answer: unknown, iterating: boolean): unknown {
    try {
      return (decodeShape(answer, answerOf(this.operation)) as { event?: unknown }).event;
    } catch (error) {
      if (iterating) streamCursor("undecoded", { cell: this.cell() });
      throw error;
    }
  }

  /** A blocking pull queues as every pull does; Rust refuses one that waits for a pull this thread has yet to finish. */
  next(cancellation: Cancellation | undefined, pumped: StreamPump | undefined, iterating: boolean): unknown {
    const stream = this.stream();
    const { ticket } = streamCursor("enter", { stream });
    try {
      const call = this.call({ ticket }, iterating);
      return this.event(pumped !== undefined ? pumped.pull(call, cancellation) : core().runBlocking(call, cancellation), iterating);
    } finally {
      streamCursor("leave", { stream, ticket });
    }
  }

  async nextAsync(cancellation: Cancellation | undefined, pumped: StreamPump | undefined, iterating: boolean): Promise<unknown> {
    const stream = this.stream();
    const { ticket } = streamCursor("enter", { stream });
    try {
      const call = this.call({ ticket }, iterating);
      return this.event(await (pumped !== undefined ? pumped.pullAsync(call, cancellation) : core().runAsync(call, cancellation)), iterating);
    } finally {
      streamCursor("leave", { stream, ticket });
    }
  }
}

// ---- classes' handles ------------------------------------------------------------------------------------------------

function hostHandle(action: string, fields: JsonObject): unknown {
  return openEnvelope(loadNative().ish_ffi_union_variant("HostHandle", encode({ action, ...fields })) as string | null);
}
const finalizer = new FinalizationRegistry<number>((id) => {
  try {
    // Rust drops the cell of a handle that was closed; only an open one is released as a command, which may call back.
    if ((hostHandle("finalize", { id }) as { release: boolean }).release) core().command("dispose_native", id);
  } catch (error) { unheard(error); /* a finalizer never raises */ }
});
/** A command of a handle that closes it: Rust runs it off this thread, which serves the callbacks it makes meanwhile. */
function handleCall(action: string, id: number): Call {
  return hostCall({ command: { action, id } });
}
function hostCall(request: JsonObject): Call {
  return { entry: "ish_ffi_host_stream_wait", payload: encode(request), session: new Session(core(), new Map(), undefined, []), mask: 0, events: false };
}
/** Where an object keeps what it borrows (the objects it was made from or was given), for as long as it lives. */
/** Reads `owners`: an asynchronous method that ends in a `finally` block calling it keeps its receiver and arguments reachable until the call settles. */
export function keepAlive(...owners: unknown[]): void {
  void owners.length;
}

/** The key under which a class gives the handle id of its object to another class (created first when it has none). */
/** The members the generated classes share with the package and not with its callers: symbol-keyed, so no caller can name them. */
export const CELL = Symbol("ish.cell");
export const DESCRIPTOR = Symbol("ish.descriptor");
export const HANDLER = Symbol("ish.handler");
export const HANDLERS = Symbol("ish.handlers");
export const HANDLE = Symbol("ish.handle");
/** The asynchronous counterpart of `HANDLE`. */
export const HANDLE_ASYNC = Symbol("ish.handle.async");

/**
 * The handle of a class. A constructible class creates its handle in its constructor (`HandleCell.of`); a class an operation returns adopts
 * the handle it was given. `close()` releases it, and, best effort, so does garbage collection.
 */
export class HandleCell {
  private readonly key: number;

  /** `response`: the answer that gave the handle; Rust keeps it in the cell, for the properties. */
  constructor(private readonly label: string, private readonly subject: string, handle = "", response?: unknown) {
    this.key = (hostHandle("new", { handle, owned: true, response }) as { id: number }).id;
    finalizer.register(this, this.key);
  }

  static of(label: string, id: string, subject: string, response?: unknown): HandleCell {
    return new HandleCell(label, subject, id, response);
  }

  private handle(action: string): string | null {
    return (hostHandle(action, { id: this.key }) as { handle: string | null }).handle;
  }

  /** The handle; of a closed one, Rust's refusal under this class's subject and name. */
  id(): string {
    return (hostHandle("read", { id: this.key, subject: this.subject, name: this.label }) as { handle: string }).handle;
  }

  async idAsync(): Promise<string> { return this.id(); }

  closed(): boolean { return hostHandle("closed", { id: this.key }) as boolean; }

  /** The cell Rust holds the handle in (a loop's pull names it). */
  cellId(): number { return this.key; }

  /** A loop over this stream was left: Rust closes one that has not stopped (and reports a close that failed); whether it closed it. */
  leave(): boolean { return (core().command("leave", this.key) as { closed: boolean }).closed; }

  async leaveAsync(): Promise<boolean> { return ((await core().runAsync(handleCall("leave", this.key), undefined)) as { closed: boolean }).closed; }

  /** A member of an answer Rust keeps in the cell: `member` of the creator's, `close_member` of the close's; undefined when it holds none. */
  member(action: "member" | "close_member", field: string, ref: Ref): unknown {
    const value = hostHandle(action, { id: this.key, field });
    return value == null ? undefined : decodeShape(value, ref);
  }

  close(): void { core().command("close_native", this.key); }

  async closeAsync(): Promise<void> { await core().runAsync(handleCall("close_native", this.key), undefined); }
}

/** Gives a class that is not built by its own constructor (a stream, an object an operation returned) its handle. */
export function adopted<T>(cls: Function, id: string, answer?: unknown): T {
  return Reflect.construct(cls, [id, answer]) as T;
}

/** Makes an instance of a class whose constructor is private: the SDK hands these classes out, the host never makes them. */
export function construct<T>(cls: Function, ...args: unknown[]): T {
  return Reflect.construct(cls, args) as T;
}

/** Streams one chunk of a host model answer. */
export class ModelChunks {
  private constructor(private readonly core: Core, private readonly id: Id) {}

  /** Sends one partial text of the answer; the handler's result is the final value. A chunk Rust refuses raises `chunk_refused`. */
  send(text: string): void {
    const status = this.core.native.ish_ffi_callback_chunk(this.id, text) as number;
    checkStatus(this.core.native, "chunk", status);
  }
}

/** Rust's own layering of requests (`agent.request.layer`): later layers override the members they hold; the SDK merges nothing itself. */
function layered(...layers: unknown[]): object {
  const answer = openEnvelope(loadNative().ish_ffi_call("agent.request.layer", encode({ layers })) as string | null) as { request: object };
  return answer.request;
}

/** `request` laid over the facade's option values (`base`) and under the members the call fixes (`pinned`, the handle among them): one layering by Rust. */
export function layer<T extends object>(request: T, base: JsonObject | null, pinned: JsonObject | null): T {
  return layered(base, request, pinned) as T;
}

/** One layer alone, as Rust answers it (a session, a server, a validation: nothing lies over the agent's own members). */
export function layerAlone<T extends object>(request: T): T { return layered(request) as T; }

// ---- calls that serve handlers ---------------------------------------------------------------------------------------

/** Something that answers Rust's requests for one callback name: an object whose route `registerRoute` recorded. */
export type Routable = object;
/** Handlers by the callback name they serve; an absent one is not registered. */
export type Handlers = { [name: string]: Routable | undefined };
/** The names of the handlers Rust selects for registration. */
export function namesOf(handlers: Handlers): string[] { return (openEnvelope(loadNative().ish_ffi_union_variant("HostBindings", JSON.stringify(Object.entries(handlers).map(([name, handler]) => ({ name, given: handler !== undefined })))) as string | null) as { bindings: { name: string }[] }).bindings.map(binding => binding.name); }

const routeKey = Symbol("ish.route");

/** The route a handler object serves its requests with, kept on the object itself. */
export function registerRoute(handler: object, route: Route): void {
  Object.defineProperty(handler, routeKey, { value: route });
}

/** A handler object that serves its requests with `route`. */
export function routed(route: Route): Routable {
  const holder = {};
  registerRoute(holder, route);
  return holder;
}

export function routeOf(handler: Routable): Route {
  return (handler as { [routeKey]: Route })[routeKey];
}

function routesOf(handlers: Handlers): Map<string, Route> {
  const plan = openEnvelope(loadNative().ish_ffi_union_variant("HostBindings", JSON.stringify(Object.entries(handlers).map(([name, handler]) => ({ name, given: handler !== undefined })))) as string | null) as { bindings: { name: string }[] };
  return new Map(plan.bindings.map(({ name }) => [name, routeOf(handlers[name] as Routable)]));
}

/** The request with the handler names Rust registers. */
export function registeredRequest(request: object, handlers: Handlers, field: string, by?: string, fallback?: boolean, omit?: boolean): JsonObject {
  const names = Object.entries(handlers).map(([name, handler]) => ({ name, given: handler !== undefined }));
  const answer = openEnvelope(loadNative().ish_ffi_union_variant("HostRegisteredBody", encode([encode(request), { field, names, by, fallback, omit_when_fallback: omit }])) as string | null) as { text: string };
  return decode(answer.text) as JsonObject;
}

/** The request with every name given, one for each function: Rust refuses a name listed twice. */
export function registeredNames(request: object, names: readonly string[], field: string): JsonObject {
  const offered = names.map((name) => ({ name, given: true }));
  const answer = openEnvelope(loadNative().ish_ffi_union_variant("HostRegisteredBody", encode([encode(request), { field, names: offered }])) as string | null) as { text: string };
  return decode(answer.text) as JsonObject;
}

/** One route serving every callback name from a table of handlers (a name that is not in the table is not registered). */
export function tableRoute(handlers: Handlers): Route {
  return (ctx, name) => {
    const names = Object.keys(handlers);
    return routeOf(handlers[names[dispatched(ctx.core.native, ctx.name, names, false)]!]!)(ctx, name);
  };
}

/** A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments. */
export function selectedRoute(handlers: Handlers, field: string, subject: string): Route {
  return (ctx) => {
    const names = Object.keys(handlers);
    const picked = openEnvelope(ctx.core.native.ish_ffi_union_variant("HostSelected", encode({ field, subject, names, arguments: ctx.args })) as string | null) as { name: string };
    return routeOf(handlers[picked.name]!)(ctx, picked.name);
  };
}

/** A call of an entry point with the handlers it serves. */
export function makeCall(core: Core, entry: string, payload: unknown, handlers: Handlers, fallback: Routable | undefined, mask: number, events: boolean): Call {
  const session = new Session(core, routesOf(handlers), fallback ? routeOf(fallback) : undefined, []);
  return { entry, payload: encode(payload), session, mask, events };
}

/** A blocking call of an operation that serves the named handlers (`registered_handlers`): the names of `handlers`, or
 * `names`, one for each function given. */
export function handlersCall(core: Core, operation: string, request: object, handlers: Handlers, names?: readonly string[]): Call {
  const registered = names === undefined ? registeredRequest(request, handlers, "registered_handlers") : registeredNames(request, names, "registered_handlers");
  const payload = { operation, payload: registered };
  return makeCall(core, "ish_ffi_call_with_completion_handlers", payload, handlers, undefined, 0, false);
}

/** Bind only the functions selected by Rust's registration plan. */
export function registeredHandlers<T>(served: Map<string, T>, plan: { handlers: string[]; installations: { handler: string; index: number }[] }, handler: (index: number) => T): [string, T][] {
  for (const binding of plan.installations) served.set(binding.handler, handler(binding.index));
  return plan.handlers.map(name => [name, served.get(name) as T]);
}

/** The handle a creator answered: Rust's answer carries it; an answer without one is an error of the call. */
/** The items of a list that may be absent: an absent list has no items (nothing is supplied in its place). */
export function itemsOf<T>(list: Iterable<T> | null | undefined): T[] {
  return list == null ? Array.from<T>({ length: 0 }) : Array.from(list);
}

const UNDECLARED = Symbol("ish.undeclared");

/** Keeps the names a value was made with that its type does not declare, for Rust (off the value's members, so nothing prints them). */
export function keepUndeclared(owner: object, given: object | undefined, declared: readonly string[]): void {
  Object.defineProperty(owner, UNDECLARED, { value: markUndeclared({}, undefined, given, declared) });
}

/** `request`, naming for Rust what `owner` and a call of it were given that their surface does not declare: Rust refuses it. */
export function markUndeclared<T extends object>(request: T, owner: object | undefined, given?: object, declared?: readonly string[]): T {
  const names = [...namedIn(request), ...namedIn((owner as { [UNDECLARED]?: object } | undefined)?.[UNDECLARED])];
  for (const name of Object.keys(Object(given))) if (!declared!.includes(name)) names.push(name);
  if (names.length) (request as { "\u0000undeclared"?: string[] })["\u0000undeclared"] = names;
  return request;
}

function namedIn(marked: object | undefined): string[] {
  return itemsOf((marked as { "\u0000undeclared"?: string[] } | undefined)?.["\u0000undeclared"]);
}

/** A call that sends no request: Rust is asked about the options alone. */
export function checkOptions(options: object | undefined, declared: readonly string[]): void {
  unionAnswer(loadNative(), "Declared", markUndeclared({}, undefined, options, declared));
}

/** The members a value type is made of: Rust refuses a value that is no plain object and a member the type does not have. */
export function checkMembers(type: string, kind: string, members: unknown, positional: number): void {
  if (members === undefined && positional < 2) return; // no argument
  callOp("host.value.require", { rule: "object", kind: (openEnvelope(loadNative().ish_ffi_union_variant("HostKind", encode({ type: typeof members, tag: Object.prototype.toString.call(members), positional })) as string | null) as { kind: string }).kind, name: type });
  callOp("host.options.validate", { kind, options: Object.keys(Object(members)) });
}

/** What `util.inspect` shows of a value type's instances: a secret member by its names only. The hook is on the prototype and not a member of the
 * type, so a plain object of the members is still a value of it. */
export function hideSecrets(type: { prototype: object }, secret: readonly string[], pairs: readonly string[]): void {
  Object.defineProperty(type.prototype, INSPECT, {
    value(this: object): object {
      return shown(this, secret, [], pairs);
    },
  });
}

type MemberRows = readonly (readonly [name: string, key: string, parent?: string])[];

/** One `[parent, key, value, emptyUnset]` row for each member of `from` that is given. */
function rowsOf(from: object | undefined, members: MemberRows, emptyUnset?: boolean): unknown[][] {
  const rows: unknown[][] = [];
  for (const [name, key, parent] of members) {
    const value = (from as JsonObject | undefined)?.[name];
    if (value != null) rows.push([parent, key, value, emptyUnset]);
  }
  return rows;
}

function setWhere(request: JsonObject, from: object | undefined, members: MemberRows, emptyUnset?: boolean): JsonObject {
  const rows = rowsOf(from, members, emptyUnset);
  if (rows.length === 0) return request;
  return (openEnvelope(loadNative().ish_ffi_union_variant("HostNestedMembers", encode([request, rows])) as string | null) as { request: JsonObject }).request;
}

/** The members of `from` that are given (not undefined or null), set in `request` under their wire key, inside `parent` when the row names one. */
export function setGiven(request: JsonObject, from: object | undefined, members: MemberRows): JsonObject { return setWhere(request, from, members); }

/** The plain text members of `from` that are given (`empty_unset` in api.json: the empty string is not set, like undefined and null), set like `setGiven`. */
export function setGivenText(request: JsonObject, from: object | undefined, members: MemberRows): JsonObject { return setWhere(request, from, members, true); }

/** The handle members of `from` that are given, set in `request` as the ids of their objects (a list as a list of ids). */
export function setHandles(request: JsonObject, from: object | undefined, members: readonly (readonly [name: string, key: string, list: boolean])[]): void {
  for (const [name, key, list] of members) {
    const value = (from as JsonObject | undefined)?.[name] as ({ [HANDLE](): string } | { [HANDLE](): string }[]) | undefined;
    if (value != null) request[key] = list ? (value as { [HANDLE](): string }[]).map((item) => item[HANDLE]()) : (value as { [HANDLE](): string })[HANDLE]();
  }
}

/** The asynchronous counterpart of `setHandles`: an object that has no handle yet is created first. */
export async function setHandlesAsync(request: JsonObject, from: object | undefined, members: readonly (readonly [name: string, key: string, list: boolean])[]): Promise<void> {
  for (const [name, key, list] of members) {
    const value = (from as JsonObject | undefined)?.[name] as ({ [HANDLE_ASYNC](): Promise<string> } | { [HANDLE_ASYNC](): Promise<string> }[]) | undefined;
    if (value != null) request[key] = list ? await Promise.all((value as { [HANDLE_ASYNC](): Promise<string> }[]).map((item) => item[HANDLE_ASYNC]())) : await (value as { [HANDLE_ASYNC](): Promise<string> })[HANDLE_ASYNC]();
  }
}

/** Set a member at the location Rust describes. */
export function setNested(request: JsonObject, parent: string | undefined, key: string, value: unknown, emptyUnset?: boolean): JsonObject {
  return (openEnvelope(loadNative().ish_ffi_union_variant("HostNestedMembers", encode([request, [[parent ?? null, key, value, emptyUnset]]])) as string | null) as { request: JsonObject }).request;
}

/** A member the SDK fills (a handle): types never show it, the SDK reads it from the response. */
export function filled(response: unknown, field: string): string | undefined {
  // A decoded response keeps the member off its public members; an answer an entry hands back as it is has it as a member.
  return (hiddenOf(response)[field] ?? (response as JsonObject)[field]) as string | undefined;
}

export function handleOf(handle: string | null | undefined): string {
  return (unionAnswer(loadNative(), "OpenedHandle", { handle }) as unknown as { handle: string }).handle;
}

