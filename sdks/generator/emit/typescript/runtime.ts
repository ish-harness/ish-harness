// The SDK runtime: the JSON codec, the native call, the completion session and the cancellation bridge. It follows the
// runtime description (sdks/generator/describe/runtime.json) exactly as the other five SDKs do. Node runs the host on one
// thread: a call that serves host callbacks while it blocks (the blocking forms) runs through a Rust pump and answers every
// callback on the calling thread; the async forms run the call on a Rust thread and answer callbacks on the event loop.
import { types } from "node:util";
import { MessageChannel, threadId, type MessagePort } from "node:worker_threads";
import { fromEnvelope, hostError, IshError, openText } from "./error-core.js";
import { loadNative, nodeSide, type Native } from "./native.js";
import { OPERATIONS, SHAPES, UNIONS, UNION_SHAPES, type Ref, type StructShape } from "./shapes.js";

/** A JSON object. */
export type JsonObject = { [key: string]: unknown };

/** The bit a blocking call or pull or-es into the `handlers` argument it spawns with: Rust then serves its handlers one at a time. */

// ---- the JSON codec ------------------------------------------------------------------------------------------------

const rawJSON = (JSON as unknown as { rawJSON: (text: string) => unknown }).rawJSON;

/** What the codec writes for a value JSON has no form of its own: bytes as base64 text (in any-JSON content as in a typed member), a date refused
 * (runtime.json json_codec: only JSON values are sent; a date is sent as the text the caller chose). `raw` is the value before its toJSON. */
function encodeRaw(raw: unknown, value: unknown): unknown {
  if (raw instanceof Uint8Array) return encodeBytes(raw);
  if (raw instanceof Date) return openEnvelope(loadNative().ish_ffi_union_variant("WireDate", "null") as string | null);
  return value;
}

/** A number JSON.stringify has no exact form for: a bigint as its digits, a non-finite number as its literal (`bareTokens`). */
function encodeNumber(written: unknown): unknown {
  return typeof written === "bigint" ? rawJSON(written.toString()) : typeof written === "number" && !Number.isFinite(written) ? rawJSON((openEnvelope(loadNative().ish_ffi_union_variant("FloatMark", JSON.stringify(String(written))) as string | null) as { marker: string }).marker) : written;
}

/** Encode each value as its wire representation. */
function encodeReplacer(this: JsonObject, key: string, value: unknown): unknown {
  return encodeNumber(encodeRaw(this[key], value));
}

/** `text` with the literals of non-finite numbers as bare tokens (`ish_ffi_union_variant("BareTokens", ..)`); a text without one is not sent. */
function bareTokens(text: string): string {
  return text.includes("e+900") ? (openEnvelope(loadNative().ish_ffi_union_variant("BareTokens", text) as string | null) as { text: string }).text : text;
}

function callMask(mask: number, allowAsync: boolean): number {
  return (openEnvelope(loadNative().ish_ffi_union_variant("CallMask", JSON.stringify([mask >>> 0, allowAsync])) as string | null) as { mask: number }).mask;
}

/** The operation envelope used by Rust's completion entry. */
function callEnvelope(operation: string, payload: string): string {
  return (openEnvelope(loadNative().ish_ffi_union_variant("CallEnvelope", JSON.stringify([operation, payload])) as string | null) as { text: string }).text;
}

/** Compact JSON: bigint values exact, non-finite numbers as the bare tokens NaN, Infinity and -Infinity (Rust refuses them). */
export function encode(value: unknown): string {
  try {
    const text = JSON.stringify(value === undefined ? null : value, encodeReplacer) as string;
    openEnvelope(loadNative().ish_ffi_wire_depth(text) as string | null);
    return bareTokens(text);
  } catch (error) {
    throw error instanceof IshError ? error : hostError("encode_failed", {}, error);
  }
}

// Rust decides what every JSON number literal is (`ish_ffi_union_variant("JsonNumbers", [literals])`), in one answer for all the numbers
// of a text:
// - Integer53: exact in IEEE-754 double -> the native number the parser read
// - Integer64: fits in signed 64-bit integer (beyond 2^53 - 1) -> bigint (TS has no native i64; observable value is exact)
// - WideInteger: integer beyond signed 64-bit -> bigint
// - Float: fraction or exponent -> the native number the parser read
// The table holds the kinds whose value is not the number the parser read.
const EXACT_NUMBER_KINDS: Record<string, (source: string) => unknown> = { Integer64: BigInt, WideInteger: BigInt };

type NumberReviver = (value: number, source: string) => unknown;

/** Parses JSON text, every number literal through `number` (a string, a boolean and a null are what the parser read). */
function parseNumbers(text: string, number: NumberReviver): unknown {
  return JSON.parse(text, ((_key: string, value: unknown, context: { source: string }) => (typeof value === "number" ? number(value, context.source) : value)) as never);
}

/** The kind Rust names for each number literal, in the order given: one native call for all of them. */
function numberKinds(sources: string[]): string[] {
  return (openEnvelope(loadNative().ish_ffi_union_variant("JsonNumbers", `[${sources.join(",")}]`) as string | null) as { kinds: string[] }).kinds;
}

/** Parses JSON text; an integer beyond 2^53 is an exact bigint. Rust is asked once, about all the numbers of the text (not at all for a
 * text without a number); the text is read again only when one of them is not the number the parser read. */
function parseJson(text: string): unknown {
  const sources: string[] = [];
  const read = parseNumbers(text, (value, source) => (sources.push(source), value));
  const exact = (sources.length > 0 ? numberKinds(sources) : []).map((kind) => EXACT_NUMBER_KINDS[kind]);
  let index = 0;
  return exact.some(Boolean) ? parseNumbers(text, (value, source) => exact[index++]?.(source) ?? value) : read;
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

type Walk = (value: never, of: never) => unknown;

/**
 * A value of a generated type with every null member left out: null and unset are the same thing for a typed member, so a
 * request never carries a null member and an answer never has one. The walk follows shapes.ts; members the type does not
 * declare, and the content of an untyped (any JSON) member, are kept exactly as they are.
 */
function codecIsRecord(value: unknown): value is JsonObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function decodeError(): never {
  throw hostError("decode_failed");
}

function encodeBytes(value: unknown): unknown {
  return value instanceof Uint8Array ? Buffer.from(value.buffer, value.byteOffset, value.byteLength).toString("base64") : value;
}

/** The encoder of each scalar kind of the shape table; a kind with no entry is written as it is. */
const ENCODE_SCALARS: { [kind: string]: (value: unknown, floats: TypedFloat[]) => unknown } = { y: encodeBytes, n: encodeFloat };

/** A typed float member on its way out: `written` is what JSON.stringify writes for it, the number itself until Rust has named the kind of its
 * literal (`writeFloats`). */
type TypedFloat = { value: number; written: unknown; toJSON: () => unknown };

/** A typed float member: a number is noted in `floats`, to be written as Rust says (`writeFloats`); any other value goes as it is. */
function encodeFloat(value: unknown, floats: TypedFloat[]): unknown {
  return typeof value === "number" ? notedFloat(value, floats) : value;
}

function notedFloat(value: number, floats: TypedFloat[]): TypedFloat {
  const float: TypedFloat = { value, written: value, toJSON: () => float.written };
  floats.push(float);
  return float;
}

/** Rust writes the literals of typed floats together, preserving the float form of whole numbers. */
function writeFloats(floats: TypedFloat[]): void {
  if (floats.length === 0) return;
  const answer = openEnvelope(loadNative().ish_ffi_union_variant("JsonNumbers", `[${floats.map((float) => String(float.value)).join(",")}]`) as string | null) as { floats: string[] };
  floats.forEach((float, index) => (float.written = rawJSON(answer.floats[index]!)));
}

/** `value` as a value of the generated type `ref` is sent (shapes.ts). */
export function encodeShape(value: unknown, ref: Ref): unknown {
  const floats: TypedFloat[] = [];
  const out = encodeWhole(value, ref, floats);
  writeFloats(floats);
  return out;
}

/** The walk of a typed value; one that nests past the stack (a definition that holds itself) is refused as the codec refuses it. */
function encodeWhole(value: unknown, ref: Ref, floats: TypedFloat[]): unknown {
  try {
    return encodeTyped(value, ref, floats);
  } catch (error) {
    throw error instanceof RangeError ? hostError("encode_failed", {}, error) : error;
  }
}

function encodeTyped(value: unknown, ref: Ref, floats: TypedFloat[]): unknown {
  return typeof ref === "object" ? encodeWalk(value, ref, floats) : ENCODE_SCALARS[ref]?.(value, floats) ?? value;
}

type EncodeWalk = (value: never, of: never, floats: TypedFloat[]) => unknown;

function encodeWalk(value: unknown, ref: Exclude<Ref, 0 | string>, floats: TypedFloat[]): unknown {
  return typeof value === "object" && value !== null ? (ENCODE_WALKS[ref[0]] as EncodeWalk)(value as never, ref[1] as never, floats) : value;
}

/** The members a `keep` type did not know when it was decoded, written back as they were. A `send` type's `extra` is a member like the
 * others: it goes to Rust as given, and Rust writes it beside the known members (or refuses it). */
function encodeExtra(value: JsonObject, shape: StructShape): JsonObject {
  return shape.keep ? { ...extraOf(value) } : {};
}

/** The members Rust sent as an explicit null: kept off the value's public members, written back as a null while they stay unset. */
const NULLS = Symbol("ish.nulls");

function nullsOf(value: JsonObject): Set<string> | undefined {
  return (value as { [NULLS]?: Set<string> })[NULLS];
}

function encodeKnownField(out: JsonObject, key: string, item: unknown, ref: Ref, floats: TypedFloat[]): void {
  if (item !== null && item !== undefined) out[key] = encodeTyped(item, ref, floats);
}

function memberAction(key: string, item: unknown, shape: StructShape): string {
  if (item == null || item === "") return openEnvelope(loadNative().ish_ffi_union_variant("WireMember", encode({
    nullish: item == null, empty_text: item === "", plain: shape.unset?.includes(key) === true,
    sent: shape.sent?.includes(key) === true,
  })) as string | null) as string;
  return "value";
}

function encodeDeclaredField(out: JsonObject, key: string, item: unknown, shape: StructShape, floats: TypedFloat[]): void {
  const action = memberAction(key, item, shape);
  if (action === "null") out[key] = null;
  if (action === "value") out[key] = encodeTyped(item, shape.fields[key]!, floats);
}

function encodeField(out: JsonObject, key: string, item: unknown, shape: StructShape, floats: TypedFloat[]): void {
  if (key in shape.fields) encodeDeclaredField(out, key, item, shape, floats);
  else out[key] = item;
}

function encodeStructFields(value: JsonObject, shape: StructShape, floats: TypedFloat[]): JsonObject {
  const out = encodeExtra(value, shape);
  for (const [key, item] of Object.entries(value)) encodeField(out, key, item, shape, floats);
  for (const [key, item] of Object.entries(hiddenOf(value))) encodeKnownField(out, key, item, shape.fields[key]!, floats);
  return encodeNulls(out, value, shape);
}

/** The members Rust sent as an explicit null and that are still unset, written back as null. */
function encodeNulls(out: JsonObject, value: JsonObject, shape: StructShape): JsonObject {
  for (const key of itemsOf(nullsOf(value))) if (key in shape.fields && value[key] == null) out[key] = null;
  return out;
}

function encodeStruct(value: JsonObject, name: string, floats: TypedFloat[]): JsonObject {
  return encodeStructFields(value, SHAPES[name]!, floats);
}

function encodeUnion(value: JsonObject, name: string, floats: TypedFloat[]): JsonObject {
  return encodeStructFields(value, UNION_SHAPES[name]!, floats);
}

function encodeList(value: unknown[], of: Ref, floats: TypedFloat[]): unknown[] {
  return Array.isArray(value) ? value.map((item) => encodeTyped(item, of, floats)) : value;
}

function encodeMap(value: JsonObject, of: Ref, floats: TypedFloat[]): JsonObject {
  return codecIsRecord(value) ? Object.fromEntries(Object.entries(value).map(([key, item]) => [key, encodeTyped(item, of, floats)])) : value;
}

const ENCODE_WALKS = { s: encodeStruct, u: encodeUnion, l: encodeList, m: encodeMap };

/** The bytes of a base64 text. Only the base64 text of the bytes is read (standard alphabet, its padding, nothing else): any other text is
 * refused with decode_failed, as every SDK refuses it. */
function decodeBytes(text: string): Uint8Array {
  unionVariant(loadNative(), "Base64", text);
  return new Uint8Array(Buffer.from(text, "base64"));
}

function decodeScalar(value: unknown, kind: string): unknown {
  unionAnswer(loadNative(), "WireType:" + kind, value);
  return kind === "y" ? decodeBytes(value as string) : kind === "n" ? Number(value) : value;
}

export function decodeShape(value: unknown, ref: Ref): unknown {
  return ref === 0 ? value : decodeTyped(value, ref);
}

function decodeTyped(value: unknown, ref: Exclude<Ref, 0>): unknown {
  if (value === null || value === undefined) decodeError();
  return typeof ref === "string" ? decodeScalar(value, ref) : (DECODE_WALKS[ref[0]] as Walk)(value as never, ref[1] as never);
}

function noteNull(out: JsonObject, key: string): void {
  const nulls = nullsOf(out) ?? new Set<string>();
  Object.defineProperty(out, NULLS, { value: nulls, enumerable: false, configurable: true });
  nulls.add(key);
}

function decodeKnownMember(out: JsonObject, key: string, item: unknown, ref: Ref): void {
  if (item === null) noteNull(out, key);
  else if (item !== undefined) out[key] = decodeShape(item, ref);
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

function decodeHidden(out: JsonObject, key: string, item: unknown, shape: StructShape): void {
  const kept = hiddenStore(out);
  if (item !== null && item !== undefined) kept[key] = decodeShape(item, shape.fields[key]!);
}

type MemberDecoder = (out: JsonObject, extra: JsonObject, key: string, item: unknown, shape: StructShape) => void;

/** How each kind of member of a struct is decoded: the shape table says which kind a member is (`route`), a member it does not list is
 * an unknown one (`extra` when the type keeps those, `drop` when it is closed). */
const DECODE_MEMBERS: { [route: string]: MemberDecoder } = {
  known: (out, _extra, key, item, shape) => decodeKnownMember(out, key, item, shape.fields[key]!),
  hidden: (out, _extra, key, item, shape) => decodeHidden(out, key, item, shape),
  extra: (_out, extra, key, item) => { extra[key] = item; },
  drop: () => undefined,
};


/** The members a `keep` type does not know: kept to round-trip, and not a member of the value (nothing prints or serialises them). */
const EXTRA = Symbol("ish.extra");

export function extraOf(value: unknown): JsonObject {
  const kept = typeof value === "object" && value !== null ? (value as { [EXTRA]?: JsonObject })[EXTRA] : undefined;
  return kept === undefined ? NO_MEMBERS : kept;
}

function decodeAttachExtra(out: JsonObject, extra: JsonObject, shape: StructShape): JsonObject {
  if (shape.open && Object.keys(extra).length > 0) {
    if (shape.keep) Object.defineProperty(out, EXTRA, { value: extra, enumerable: false, configurable: true });
    else out.extra = extra;
  }
  return out;
}

/** The hook `util.inspect` (and so `console.log`) asks for a value's text. */
export const INSPECT: unique symbol = Symbol.for("nodejs.util.inspect.custom") as never;

/** A secret member as debug text shows it: Rust's answer (`ish_ffi_union_variant`). Only a member that is a list of name-value pairs shows
 * their names. Debug text never fails: a value that cannot be sent is hidden whole. */
function redacted(value: unknown, union: string): unknown {
  if (value === undefined || value === null) return value;
  try {
    return (openEnvelope(loadNative().ish_ffi_union_variant(union, encode(value)) as string | null) as { shown: unknown }).shown;
  } catch {
    return "@@REDACTED@@";
  }
}

/** What `util.inspect` shows of a value with secret members: a copy under the same class name. `m` is where a class keeps its members. */
export function shown(value: object, secret: readonly string[], dropped: readonly string[], pairs: readonly string[]): object {
  const members = Object.entries(value)
    .filter(([key]) => !dropped.includes(key))
    .map(([key, item]) => [key, shownMember(key, item, secret, pairs)]);
  const copy = Object.create(Object.getPrototypeOf(value) as object) as object;
  Object.defineProperty(copy, INSPECT, { value: undefined }); // shadows the class's own hook: the copy is shown as it is
  return Object.defineProperties(copy, Object.fromEntries(members.map(([key, item]) => [key as string, { value: item, enumerable: true }])));
}

function shownMember(key: string, item: unknown, secret: readonly string[], pairs: readonly string[]): unknown {
  if (key === "m") return shown(item as object, secret, [], pairs);
  return secret.includes(key) ? redacted(item, pairs.includes(key) ? "DebugText" : "DebugValues") : item;
}

function attachShown(out: JsonObject, { secret, pairs }: StructShape): JsonObject {
  if (secret !== undefined) Object.defineProperty(out, INSPECT, { value: () => shown(out, secret, [], pairs!), enumerable: false, configurable: true });
  return out;
}

function decodeStruct(value: unknown, name: string): JsonObject {
  unionAnswer(loadNative(), "WireType:o", value);
  const object = value as JsonObject;
  const shape = SHAPES[name]!;
  const out: JsonObject = {};
  const extra: JsonObject = {};
  const keys = Object.keys(object);
  const routes = openEnvelope(loadNative().ish_ffi_union_variant("WireRoutes", encode({ keys, routes: shape.route, open: shape.open })) as string | null) as string[];
  keys.forEach((key, index) => DECODE_MEMBERS[routes[index]!]!(out, extra, key, object[key], shape));
  return attachShown(decodeAttachExtra(out, extra, shape), shape);
}

function decodeSum(value: unknown, name: string): JsonObject {
  unionAnswer(loadNative(), "WireType:o", value);
  let variant: string;
  try {
    variant = unionVariant(loadNative(), name, value);
  } catch {
    decodeError();
  }
  return UNIONS[name]?.includes(variant) ? decodeStruct(value, variant) : decodeError();
}

function decodeList(value: unknown, of: Ref): unknown[] {
  unionAnswer(loadNative(), "WireType:a", value);
  return (value as unknown[]).map((item) => decodeShape(item, of));
}

function decodeMap(value: unknown, of: Ref): JsonObject {
  unionAnswer(loadNative(), "WireType:o", value);
  return Object.fromEntries(Object.entries(value as JsonObject).map(([key, item]) => [key, decodeShape(item, of)]));
}

const DECODE_WALKS = { s: decodeStruct, u: decodeSum, l: decodeList, m: decodeMap };

function typesOf(operation: string): [Ref, Ref] {
  return OPERATIONS[operation] ?? [0, 0];
}

// ---- envelopes and errors -------------------------------------------------------------------------------------------

/** The data of a response envelope, or its error: the typed error of its code with Rust's message verbatim. */
export function openEnvelope(text: string | null, session?: Session): unknown {
  const native = loadNative();
  return openText(text, (raw) => native.ish_ffi_envelope_normalize(raw) as string | null, parseJson, session === undefined ? undefined : (details) => session.causeOf(details));
}

/**
 * A host error as Rust's failure report: {type, message}, plus code and details when it is a typed ISH error that has a code; Rust derives
 * everything else. An error whose own text cannot be read (its message or its conversion to text throws) is reported by its type: the
 * request is always answered.
 */
export function report(error: unknown): string {
  const build = (input: object) => (openEnvelope(loadNative().ish_ffi_union_variant("HostFailureReport", encode(input)) as string | null) as { report: object }).report;
  try {
    const known = error instanceof IshError ? error : undefined;
    return encode(build({ message: error instanceof Error ? error.message : String(error), code: known?.code, details: known?.details }));
  } catch {
    return encode(build({ fallback: typeof error }));
  }
}

/** Rust's answer for the JSON `value` under `unionName` (`ish_ffi_union_variant`): the variant it belongs to and what the union adds. */
export function unionAnswer(native: Native, unionName: string, value: unknown): { variant: string; milliseconds: number } {
  return openEnvelope(native.ish_ffi_union_variant(unionName, encode(value)) as string | null) as { variant: string; milliseconds: number };
}

function hostAccepted(native: Native, kind: string, status: number): boolean {
  return (openEnvelope(native.ish_ffi_union_variant("HostStatus:" + kind, encode(status)) as string | null) as { accepted: boolean }).accepted;
}

/** Asks Rust which variant of `unionName` the JSON `value` belongs to. */
export function unionVariant(native: Native, unionName: string, value: unknown): string {
  return unionAnswer(native, unionName, value).variant;
}

/** Rust's own error for a state the host found (a handle is closed, a handler is not registered, ...). */
export function requireState(native: Native, subject: string, state: string, name?: string): never {
  const payload = encode({ subject, state, name });
  openEnvelope(native.ish_ffi_call("@@REQUIRE_OP@@", payload));
  throw hostError("state_unexpected", { subject, state });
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
  } catch {
    // a finalizer never raises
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
    const { subscriptions } = listenerCommand<{ subscriptions: Id[] }>(this.native, "cancel", { id: this.listeners });
    for (const id of subscriptions) {
      const callback = this.callbacks.get(id)!;
      this.callbacks.delete(id);
      callback();
    }
  }

  /** Whether the cancellation fired (Rust's token state). */
  isCancelled(): boolean {
    return (this.native.ish_ffi_cancellation_token_is_cancelled_id(this.token) as number) === 1;
  }

  /** Runs `cb` when cancelled (at once when already cancelled); returns an unsubscribe function. */
  onCancel(cb: () => void): () => void {
    const { subscription } = listenerCommand<{ subscription: Id | null }>(this.native, "add", { id: this.listeners });
    if (subscription === null) { cb(); return () => undefined; }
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

/** The Rust token a call runs under: the Cancellation's own, or 0 (no token) when the caller gave none. */
export function tokenIdOf(cancellation: Cancellation | undefined): Id {
  return cancellation === undefined ? 0 : (cancellation as unknown as { token: Id }).token;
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

/** Releases the Rust token of a Cancellation now (a handler's, when its request ends). */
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

  /** Whether nothing of the function runs or will run: its request is `over` and it has not started. */
  dropped(over: boolean): boolean {
    return over && !this.started;
  }
}

/** A typed function of the application as the body of a handler: the request is read as `asked`, the answer (a promise's too) is sent as `answered`. */
export function typedFunction<A, R>(run: (request: A) => R | Promise<R>, asked: Ref, answered: Ref | undefined): (name: string, args: unknown) => unknown {
  const send = (answer: unknown): unknown => (answered === undefined || answer == null ? null : encodeShape(answer, answered));
  return (_name, args) => {
    const answer = run(decodeShape(args, asked) as A);
    return isThenable(answer) ? Promise.resolve(answer).then(send) : send(answer);
  };
}

/** Puts the handler of a function that was given into the table, under its callback name. */
export function serveGiven<F>(handlers: Handlers, name: string, run: F | undefined, handler: (run: F) => Routable): void {
  if (run !== undefined) handlers[name] = handler(run);
}

/** One request of Rust to the host. */
export interface Ctx { name: string; args: unknown; cancellation: Cancellation; id: Id; core: Core }
/** Serves one request under the callback name `name` (the table or selector route that chose the handler gives it). */
export type Route = (ctx: Ctx, name: string) => Work;

/** The handlers of one call, or of a retained session, by callback name; and what ends it. */
export class Session {
  readonly id: number;
  readonly pending = new Map<string, Cancellation>();
  private readonly kept = new Map<string, unknown>();
  done: ((text: string) => void) | undefined;
  onClosed: (() => void) | undefined;
  /** The Rust token the call runs under (0: none); the Cancellation of each of its requests reads it too. */
  callToken: Id | undefined;

  constructor(readonly core: Core, readonly routes: Map<string, Route>, readonly fallback: Route | undefined, readonly closed: string[]) {
    this.id = Number(core.native.ish_ffi_session_id()); // Rust's, so no other environment of the process gives one of its own
  }

  /** Starts one request: its cancellation primitive and the route's answer. */
  work(name: string, args: unknown, id: Id): Work {
    const cancellation = requestCancellation(this.callToken);
    this.pending.set(String(id), cancellation);
    const choice = (openEnvelope(this.core.native.ish_ffi_union_variant("HostDispatch", encode({ name, names: [...this.routes.keys()], fallback: this.fallback !== undefined })) as string | null) as JsonObject).route;
    const route = choice === "named" ? this.routes.get(name) : choice === "fallback" ? this.fallback : undefined;
    return route === undefined ? requireState(this.core.native, "handler", "not_registered", name) : route({ name, args, cancellation, id, core: this.core }, name);
  }

  private cause(action: string, id?: Id): JsonObject {
    return openEnvelope(this.core.native.ish_ffi_union_variant("HostCauses", encode({ action, session: this.id, id: id === undefined ? undefined : String(id) })) as string | null) as JsonObject;
  }

  /** The host error named by an error envelope. */
  causeOf(details: JsonObject): unknown {
    const id = (openEnvelope(this.core.native.ish_ffi_union_variant("WireSelectedId:callback_id", encode(details)) as string | null) as { key: Id | null }).key;
    if (id === null) return undefined;
    const state = this.cause("take", id);
    const error = state.found ? (state.remove ? this.core.host.failures : this.kept).get(String(id)) : undefined;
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
    cancellation !== undefined && releaseCancellation(cancellation);
  }

  /** Retains the causes a finished stream can still report. */
  retire(): void {
    for (const id of this.cause("retire").retired as string[]) {
      this.kept.set(id, this.core.host.failures.get(id));
      this.core.host.failures.delete(id);
    }
  }

  /** Releases this session's causes. */
  forget(): void {
    for (const id of this.cause("forget").remove as string[]) {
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
  private port: MessagePort | undefined;

  constructor(readonly native: Native) {
    const node = nodeSide();
    this.notify = node.notify;
    this.shared = native.ish_ffi_pump_create();
    const status = Number(node.watch(Number(this.shared), () => this.drain()));
    if (status !== 0) throw hostError("spawn_failed", { status });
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
    for (let text = next(); text !== null; text = next()) {
      const item = decode(text) as Item;
      this.take(item.id as Id, item.name as string, item.args as string, item.session as number);
    }
  }

  /** Keeps the event loop alive while `owner` waits for a started call, and `owner` reachable: what a pump or a session waits for is
   * otherwise referenced only from itself once its stream is closed, and a collection would take the wait with it. */
  hold(owner: object, on: boolean): void {
    on ? this.held.add(owner) : this.held.delete(owner);
    this.waiting = this.held.size;
    this.port ??= new MessageChannel().port1.on("message", () => undefined);
    this.waiting > 0 ? this.port.ref() : this.port.unref();
  }

  /** One notification of the pump: that of a session that has ended is dropped. */
  private take(id: Id, name: string, args: string, user: number): void {
    const session = this.sessions.get(user);
    session !== undefined && this.deliver(session, id, name, args);
  }

  /** One notification of a session: a notice (id 0) runs on a later turn of the event loop, a request is served. */
  private deliver(session: Session, id: Id, name: string, args: string): void {
    if (String(id) === "0") setImmediate(() => this.notice(session, name, args));
    else serve(this, session, id, name, args, false);
  }

  /** The reserved notices (id 0): none of them runs a handler. */
  notice(session: Session, name: string, args: string): void {
    try {
      (NOTICES[name] ?? closedNotice)(this, session, name, args);
    } catch {
      // A notice has no caller its failure could reach.
    }
  }

  /** Ends a retained session: it is released and its closed hook runs. */
  release(session: Session): void {
    this.unroute(session);
    this.sessions.delete(session.id);
    session.forget();
    session.onClosed?.();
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
  __ish_cancel: (_host, session, _name, args) => session.pending.get(String((decode(args) as { id: Id }).id))?.cancel(),
  __ish_done: (_host, session, _name, args) => session.done?.(args),
};

const closedNotice = (host: Host, session: Session, name: string): void => {
  session.closed.includes(name) && host.release(session);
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
    if (work.later === undefined) {
      host.complete(id, work.value);
      return end();
    }
    (inline ? refuseLater : awaitLater)(host, session, id, work, end);
  } catch (error) {
    host.fail(session, id, error);
    end();
  }
}

/** A later answer of a request served inline is rejected, Rust words the error; a function that runs already keeps its Cancellation until its
 * promise ends: the request's __ish_cancel notice is still to come. */
function refuseLater(host: Host, _session: Session, id: Id, work: Work, end: () => void): void {
  host.native.ish_ffi_callback_reject_async(id);
  work.dropped(true) ? end() : work.later!().then(end, end);
}

/** Rust refuses a later answer, now or later, when a blocking operation holds this thread and cannot end without it. A request that is over
 * (refused, cancelled, timed out) starts no function, but one that runs already keeps its Cancellation until it ends: the request's
 * __ish_cancel notice is still to come, and Rust ignores the late answer. */
function awaitLater(host: Host, session: Session, id: Id, work: Work, end: () => void): void {
  if (work.dropped(!hostAccepted(host.native, "placed", host.native.ish_ffi_callback_on_loop(id, EVENT_LOOP) as number))) return end();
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
      return openEnvelope(pumped.finish(), causeSession ?? call.session);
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
      unionVariant(this.native, "OpenedHandle", data); // an answer without a handle retains nothing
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
  const [asked, answered] = typesOf(operation);
  return decodeShape(core().call(operation, encodeShape(request, asked), cancellation, session), answered);
}

export async function callOpAsync(operation: string, request: unknown, cancellation?: Cancellation, session?: Session): Promise<unknown> {
  const [asked, answered] = typesOf(operation);
  return decodeShape(await core().callAsync(operation, encodeShape(request, asked), cancellation, session), answered);
}

export function callWithHandlers(operation: string, request: object, handlers: Handlers, cancellation: Cancellation | undefined): unknown {
  const [asked, answered] = typesOf(operation);
  return decodeShape(core().runBlocking(handlersCall(core(), operation, encodeShape(request, asked) as object, handlers), cancellation), answered);
}

export async function callWithHandlersAsync(operation: string, request: object, handlers: Handlers, cancellation: Cancellation | undefined): Promise<unknown> {
  const [asked, answered] = typesOf(operation);
  return decodeShape(await core().runAsync(handlersCall(core(), operation, encodeShape(request, asked) as object, handlers), cancellation), answered);
}

/** Runs a non-completion native step asynchronously on a microtask turn (never synchronously on the caller). */
export async function offload<T>(work: () => T): Promise<T> {
  await Promise.resolve();
  return work();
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
export function openAgentHost(open: string, closed: string, handlers: Handlers, mask: number, operation: string, request: unknown): string {
  encode(encodeShape(request, typesOf(operation)[0])); // a request that cannot be sent is refused, as the call would, before anything is opened for it
  return handleOf(retain(open, { handlers: mask }, new Session(core(), routesOf(handlers), undefined, [closed])).handle);
}

/** A call: its entry point, its payload, the handlers it serves and the callback kinds it announces. */
export interface Call { entry: string; payload: string; session: Session; mask: number; events: boolean }

function spawnFailed(core: Core, session: Session, status: number): never {
  core.host.unroute(session);
  core.host.sessions.delete(session.id);
  throw hostError("spawn_failed", { status });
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
  hostAccepted(core.native, "spawn", status) ? core.host.hold(call.session, true) : spawnFailed(core, call.session, status);
  return done;
}

interface Item { id?: Id; name?: string; args?: string; event?: string; routed?: boolean; needed?: boolean; session?: number; call?: number }

/** Whether the item is the final notice of a call spawned on the pump (its response envelope is `args`). */
function finalNotice(item: Item): boolean {
  return item.name === "__ish_done" && !item.routed;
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
  if (String(id) === "0") host.notice(session, name, args);
  // `needed` (Rust's mark on a routed item) says the blocked call cannot end before this request is answered.
  else serve(host, session, id, name, args, !item.routed || item.needed!);
}

/** Releases the pump of a blocking run or stream that is collected without having been released. */
const pumpFinalizer = new FinalizationRegistry<{ native: Native; id: unknown }>(({ native, id }) => {
  try {
    native.ish_ffi_pump_release(id);
  } catch {
    // a finalizer never raises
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
  private done: string | undefined;
  /** The calls spawned on the pump: Rust numbers each call's notifications (`call`), the run is call 1. */
  private calls = 0;
  /** The asynchronous waits by the number of the call they wait for, and what ends the pump once they are over. */
  private readonly waiting = new Map<number, (envelope: string) => void>();
  private watched = false;
  private released = false;

  constructor(private readonly core: Core, private readonly call: Call, tokenId: Id) {
    const native = core.native;
    this.id = native.ish_ffi_pump_create();
    try {
      const status = native.ish_ffi_pump_spawn(this.id, call.entry, call.payload, 0, tokenId, 0, callMask(call.mask, false)) as number;
      if (!hostAccepted(native, "spawn", status)) spawnFailed(core, call.session, status);
      this.calls = 1;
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
    if (item.call === 1) this.done = item.args;
    this.waiting.get(item.call as number)?.(item.args as string);
  }

  /** Serves what the pump holds, without blocking. */
  private drain(): void {
    const next = (): string | null => this.core.native.ish_ffi_pump_next(0, this.id) as string | null;
    for (let text = next(); text !== null; text = next()) this.serve(decode(text) as Item);
  }

  /** Has the event loop drain the pump whenever it holds something: from then on the thread need not block on it. */
  private watch(): void {
    if (this.watched) return;
    const pump = new WeakRef(this);
    const status = Number(nodeSide().watch(Number(this.id), () => pump.deref()?.drain()));
    if (status !== 0) throw hostError("spawn_failed", { status });
    this.watched = true;
  }

  /** The envelope of spawned call `call`, served from the event loop, which is kept alive meanwhile (and this pump with it). */
  private async answered(call: number): Promise<string> {
    this.watch();
    this.core.host.hold(this, true);
    try {
      return await new Promise<string>((resolve) => {
        this.waiting.set(call, resolve);
        setImmediate(() => this.drain());
      });
    } finally {
      this.waiting.delete(call);
      this.core.host.hold(this, this.waiting.size > 0);
      if (this.released && this.waiting.size === 0) this.release();
    }
  }

  /** Spawns one operation on the pump and returns its call number. */
  private spawnCall(operation: string, request: object, cancellation?: Cancellation): number {
    const payload = callEnvelope(operation, encode(request));
    const status = this.core.native.ish_ffi_pump_spawn(this.id, "ish_ffi_call", payload, 0, tokenIdOf(cancellation), 0, 0) as number;
    if (!hostAccepted(this.core.native, "spawn", status)) spawnFailed(this.core, this.call.session, status);
    return ++this.calls;
  }

  /** One operation of the stream, answered by its own final notice (matched by its call number); the answer is not yet decoded. */
  take(operation: string, request: object, cancellation?: Cancellation): unknown {
    const call = this.spawnCall(operation, request, cancellation);
    for (;;) {
      const item = this.next();
      if (finalNotice(item) && item.call === call) return openEnvelope(item.args as string, this.call.session);
      this.serve(item);
    }
  }

  /** `take` without blocking the thread. */
  async takeAsync(operation: string, request: object, cancellation?: Cancellation): Promise<unknown> {
    return openEnvelope(await this.answered(this.spawnCall(operation, request, cancellation)), this.call.session);
  }

  /** `finish` without blocking the thread. A released pump (the stream was closed) is sent no more: there is nothing to wait for. */
  async finishAsync(): Promise<void> {
    if (this.done === undefined && !this.released) await this.answered(1);
  }

  /** The run's response envelope, once the run has ended. */
  finish(): string {
    while (this.done === undefined) this.serve(this.next());
    return this.done;
  }

  /** Ends the pump, once no asynchronous wait is left on it: what it still holds for a retained session goes back to that session. */
  release(): void {
    this.released = true;
    if (this.waiting.size > 0) return;
    pumpFinalizer.unregister(this);
    this.core.native.ish_ffi_pump_release(this.id);
  }
}

/**
 * The pulls of one stream. Each names in `after` the last event handed out, which is what Rust needs to answer the event behind it (and the same
 * event again after a pull that was cancelled). Asynchronous pulls run one at a time, in the order they were made.
 */
export function streamCursor(action: string, fields: JsonObject): JsonObject {
  return openEnvelope(loadNative().ish_ffi_union_variant("HostStream", encode({ action, ...fields })) as string | null) as JsonObject;
}

export class Pulls {
  constructor(private readonly operation: string, private readonly stream: () => string) {}

  request(): JsonObject { return streamCursor("request", { stream: this.stream() }); }

  hand(answer: unknown, request: JsonObject): unknown {
    streamCursor("receive", { stream: request.stream, request, answer });
    return this.event(answer);
  }

  private event(answer: unknown): unknown {
    return (decodeShape(answer, typesOf(this.operation)[1]) as { event?: unknown }).event ?? undefined;
  }

  next(cancellation?: Cancellation): unknown {
    const request = this.request(); return this.hand(core().call(this.operation, encodeShape(request, typesOf(this.operation)[0]), cancellation), request);
  }

  nextAsync(cancellation?: Cancellation, pumped?: StreamPump): Promise<unknown> {
    const stream = this.stream();
    const turn = streamCursor("enter", { stream });
    return this.ordered(stream, turn.ticket, turn.ready, cancellation, pumped);
  }

  private async ordered(stream: string, ticket: unknown, ready: unknown, cancellation?: Cancellation, pumped?: StreamPump): Promise<unknown> {
    try {
      if (!ready) await core().runAsync({ entry: "ish_ffi_host_stream_wait", payload: encode({ stream, ticket }), session: new Session(core(), new Map(), undefined, []), mask: 0, events: false }, cancellation);
      return await this.fresh(cancellation, pumped);
    } finally {
      streamCursor("leave", { stream, ticket });
    }
  }

  private async fresh(cancellation?: Cancellation, pumped?: StreamPump): Promise<unknown> {
    let request, answer, accepted;
    do {
      request = this.request();
      answer = await (pumped !== undefined
        ? pumped.takeAsync(this.operation, request, cancellation)
        : core().callAsync(this.operation, encodeShape(request, typesOf(this.operation)[0]), cancellation));
      accepted = streamCursor("try_receive", { stream: request.stream, request, answer }).accepted;
    } while (!accepted);
    return this.event(answer);
  }
}

// ---- classes' handles ------------------------------------------------------------------------------------------------

function hostHandle(action: string, fields: JsonObject): unknown {
  return openEnvelope(loadNative().ish_ffi_union_variant("HostHandle", encode({ action, ...fields })) as string | null);
}
const finalizer = new FinalizationRegistry<number>((id) => {
  try {
    const handle = (hostHandle("dispose", { id }) as { handle: string | null }).handle;
    if (handle !== null) core().call("@@RELEASE_OP@@", { handle });
  } catch { /* a finalizer never raises */ }
});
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

  constructor(private readonly label: string, private readonly subject: string) {
    this.key = (hostHandle("new", { handle: "", owned: true }) as { id: number }).id;
    finalizer.register(this, this.key);
  }

  static of(label: string, id: string, subject: string): HandleCell {
    const cell = new HandleCell(label, subject);
    cell.adopt(id);
    return cell;
  }

  private handle(action: string): string | null {
    return (hostHandle(action, { id: this.key }) as { handle: string | null }).handle;
  }

  adopt(id: string): string {
    hostHandle("adopt", { id: this.key, handle: id });
    return id;
  }

  id(): string {
    const handle = this.handle("read");
    if (handle === null) return requireState(core().native, this.subject, "closed", this.label || undefined);
    return handle;
  }

  async idAsync(): Promise<string> { return this.id(); }

  closed(): boolean { return hostHandle("closed", { id: this.key }) as boolean; }

  get closeAnswer(): unknown {
    return hostHandle("answer", { id: this.key }) ?? undefined;
  }

  close(): void {
    const handle = this.handle("close");
    if (handle !== null) {
      const answer = core().call("@@CLOSE_OP@@", { handle });
      hostHandle("answered", { id: this.key, answer });
    }
  }

  async closeAsync(): Promise<void> {
    const handle = this.handle("close");
    if (handle !== null) {
      const answer = await core().callAsync("@@CLOSE_OP@@", { handle });
      hostHandle("answered", { id: this.key, answer });
    }
  }
}

/** Gives a class that is not built by its own constructor (a stream, an object an operation returned) its handle. */
export function adopted<T>(cls: Function, id: string, created?: unknown): T {
  const object = Reflect.construct(cls, []) as { [CELL]: HandleCell; created?: unknown };
  object[CELL].adopt(id);
  if (created !== undefined) object.created = created;
  return object as unknown as T;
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
    if (!hostAccepted(this.core.native, "chunk", status)) throw hostError("chunk_refused", { status });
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
export function layerAlone<T extends object>(request: T): T {
  return layered(request) as T;
}

/** `request` with the one member the call names itself (the registered handler names, the stream handle). */
export function withMember<T extends object>(request: T, key: string, value: unknown): T {
  (request as Record<string, unknown>)[key] = value;
  return request;
}

// ---- calls that serve handlers ---------------------------------------------------------------------------------------

/** Something that answers Rust's requests for one callback name: an object whose route `registerRoute` recorded. */
export type Routable = object;
/** Handlers by the callback name they serve; an absent one is not registered. */
export type Handlers = { [name: string]: Routable | undefined };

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
  const given = Object.entries(handlers).filter(([, handler]) => handler !== undefined);
  return new Map(given.map(([name, handler]) => [name, routeOf(handler as Routable)]));
}

/** The names of the handlers given: what the call declares to Rust (`registered_handlers`), whose order Rust decides. */
export function namesOf(handlers: Handlers): string[] {
  return Object.keys(handlers).filter((name) => handlers[name] !== undefined);
}

/** One route serving every callback name from a table of handlers (a name that is not in the table is not registered). */
export function tableRoute(handlers: Handlers): Route {
  return (ctx, name) => {
    const handler = handlers[ctx.name];
    return handler === undefined ? requireState(ctx.core.native, "handler", "not_registered", ctx.name) : routeOf(handler)(ctx, name);
  };
}

/** A route for one reserved callback name whose requests pick the handler by the member `field` of their arguments. */
export function selectedRoute(handlers: Handlers, field: string, subject: string): Route {
  return (ctx) => {
    const key = (openEnvelope(loadNative().ish_ffi_union_variant("WireSelected:" + field, encode(ctx.args)) as string | null) as { key: string | null }).key ?? undefined;
    const handler = key === undefined ? undefined : handlers[key];
    return handler === undefined ? requireState(ctx.core.native, subject, "not_registered", key) : routeOf(handler)(ctx, key!);
  };
}

/** A call of an entry point with the handlers it serves. */
export function makeCall(core: Core, entry: string, payload: unknown, handlers: Handlers, fallback: Routable | undefined, mask: number, events: boolean): Call {
  const session = new Session(core, routesOf(handlers), fallback ? routeOf(fallback) : undefined, []);
  return { entry, payload: encode(payload), session, mask, events };
}

/** A blocking call of an operation that serves the named handlers (`registered_handlers`). */
export function handlersCall(core: Core, operation: string, request: object, handlers: Handlers): Call {
  const payload = { operation, payload: withMember(request, "registered_handlers", namesOf(handlers)) };
  return makeCall(core, "ish_ffi_call_with_completion_handlers", payload, handlers, undefined, 0, false);
}

/** Runs the call that ends a retained session's class: the closing handler, its answer ignored. */
export function fireAndForget(core: Core, handler: Routable | undefined): void {
  const report = (error: unknown) => unionAnswer(core.native, "HostStorage", { error: String(error) });
  try {
    const answer = handler ? routeOf(handler)({ name: "", args: null, cancellation: new Cancellation(), id: 0, core }, "") : undefined;
    answer?.later?.().catch(report);
  } catch (error) { report(error); }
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

/** A call's options: Rust refuses (`state_unexpected`) an option the method does not declare, never dropping it. */
export function rejectUnknown(options: object | undefined, allowed: readonly string[]): void {
  openEnvelope(loadNative().ish_ffi_union_variant("CallOptions", encode({ given: Object.keys(Object(options)), allowed })) as string | null);
}

/** The members a value type is made of: Rust refuses a value that is no plain object and a member the type does not have. */
export function checkMembers(type: string, kind: string, members: unknown): void {
  if (members == null) return;
  callOp("host.value.require", { rule: "object", kind: (openEnvelope(loadNative().ish_ffi_union_variant("HostKind", encode({ type: typeof members, tag: Object.prototype.toString.call(members) })) as string | null) as { kind: string }).kind, name: type });
  callOp("host.options.validate", { kind, options: Object.keys(members) });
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

function setWhere(request: JsonObject, from: object | undefined, members: MemberRows, given: (value: unknown) => boolean): JsonObject {
  for (const [name, key, parent] of members) {
    const value = (from as JsonObject | undefined)?.[name];
    if (given(value)) request = setNested(request, parent, key, value);
  }
  return request;
}

/** The members of `from` that are given (not undefined or null), set in `request` under their wire key, inside `parent` when the row names one. */
export function setGiven(request: JsonObject, from: object | undefined, members: MemberRows): JsonObject {
  return setWhere(request, from, members, (value) => value != null);
}

/** The plain text members of `from` that are given (`empty_unset` in api.json: the empty string is not set, like undefined and null), set like `setGiven`. */
export function setGivenText(request: JsonObject, from: object | undefined, members: MemberRows): JsonObject {
  return setWhere(request, from, members, (value) => value != null && value !== "");
}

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
export function setNested(request: JsonObject, parent: string | undefined, key: string, value: unknown): JsonObject {
  return (openEnvelope(loadNative().ish_ffi_union_variant("HostNestedMember", encode([request, parent ?? null, key, value])) as string | null) as { request: JsonObject }).request;
}

/** A member the SDK fills (a handle): types never show it, the SDK reads it from the response. */
export function filled(response: unknown, field: string): string | undefined {
  // A decoded response keeps the member off its public members; an answer an entry hands back as it is has it as a member.
  return (hiddenOf(response)[field] ?? (response as JsonObject)[field]) as string | undefined;
}

export const handleOf = (handle: string | null | undefined): string => handle ?? (() => { throw hostError("no_handle"); })();

