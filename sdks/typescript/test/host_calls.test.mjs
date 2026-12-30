import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as later } from "node:timers/promises";
import v8 from "node:v8";
import vm from "node:vm";
import * as ish from "../dist/index.js";
import { loadNative } from "../dist/native.js";
import { callOp, decodeShape, encode, filled, setGiven } from "../dist/runtime.js";

/** The names Rust is asked about (`ish_ffi_union_variant`) while `work` runs. */
async function askedDuring(work) {
  const native = loadNative();
  const original = native.ish_ffi_union_variant;
  const asked = [];
  native.ish_ffi_union_variant = (name, value) => (asked.push(name), original(name, value));
  try {
    await work();
  } finally {
    native.ish_ffi_union_variant = original;
  }
  return asked;
}

test("the calls of a response and of a request do not grow with their values", async () => {
  const run = async (count) => {
    let decoded;
    let parts;
    let sent;
    const answered = Array.from({ length: count }, (_, at) => ({ cleared: null, unknown: at }));
    const content = Array.from({ length: count }, () => ({ type: "text", text: "a" }));
    const decoding = await askedDuring(() => {
      decoded = decodeShape(answered, ["l", ["s", "A2aClearResponse"]]);
      parts = decodeShape(content, ["l", ["u", "ContentPart"]]);
    });
    const encoding = await askedDuring(() => {
      sent = encode(decoded);
    });
    const plain = await askedDuring(() => encode(decoded));
    assert.deepEqual(parts, content);
    assert.equal(sent, JSON.stringify(Array.from({ length: count }, (_, at) => ({ unknown: at, cleared: null }))));
    return { decoding, encoding, plain };
  };
  assert.deepEqual(await run(40), await run(1));
});

test("the members of a request are placed in one call", async () => {
  let request;
  const asked = await askedDuring(() => {
    request = setGiven({}, { a: 1, b: "two", c: undefined, d: 4 }, [["a", "a"], ["b", "b", "inner"], ["c", "c"], ["d", "d", "inner"]]);
  });
  assert.deepEqual(request, { a: 1, inner: { b: "two", d: 4 } });
  assert.equal(asked.filter((name) => name === "HostNestedMembers").length, 1);
});

test("the finalizer of a closed object makes no command", async () => {
  v8.setFlagsFromString("--expose-gc");
  const collect = vm.runInNewContext("gc");
  const settle = async () => {
    for (let turn = 0; turn < 10; turn += 1) {
      collect();
      await later(5);
    }
  };
  await settle();
  (() => {
    for (let at = 0; at < 5; at += 1) new ish.Scratchpad().close();
  })();
  const asked = await askedDuring(settle);
  assert.equal(asked.filter((name) => name === "HostHandle").length, 5, asked.join());
  assert.ok(!asked.includes("HostRouting"), asked.join());
});

test("opening a stream sends no request of its own", async () => {
  const native = loadNative();
  const original = native.ish_ffi_union_variant;
  const sent = [];
  native.ish_ffi_union_variant = (name, value) => (sent.push(String(value)), original(name, value));
  try {
    const stream = new ish.Agent({ model_handler: () => ({ content: "done" }) }).stream("a prompt to find");
    for await (const _event of stream);
  } finally {
    native.ish_ffi_union_variant = original;
  }
  assert.ok(sent.some((value) => value === '{"action":"open"}'), sent.join("\n"));
});

const RACING_TOOL_CHILD = `
import * as ish from ${JSON.stringify(new URL("../dist/index.js", import.meta.url).href)};
const work = new ish.Tool("work", "Works.", { type: "object" }, (_args, cancellation) => Promise.race([Promise.resolve("done"), cancellation.wait(1)]));
let calls = 0;
const model_handler = () => (++calls === 1 ? { tool_calls: [{ id: "call_1", name: "work", arguments: {} }] } : { content: "finished" });
const result = await new ish.Agent({ tools: [work], model_handler }).runAsync("x");
process.on("exit", (code) => console.log(result.content + " " + code));
`;

test("a wait that outlives its run ends without failing the process", () => {
  const child = spawnSync(process.execPath, ["--input-type=module", "-e", RACING_TOOL_CHILD], { encoding: "utf8", timeout: 60_000 });
  assert.equal(child.status, 0, `${child.stdout}${child.stderr}`);
  assert.equal(child.stdout.trim(), "finished 0");
});

/** The record member and every mark of the codec, as a caller's own text. */
const RESERVED = ["\u0000ish", "1e+9990", "1e+9001", "1e+9002", "1e+9003", "4614253070214989087e+9998", "1078530011e+9994", '"\u0000ish":[1e+9990,{},{},[]]'];

test("a caller's prompt, tool argument and metadata arrive as given, whatever they spell", () => {
  for (const text of RESERVED) {
    const argument = { [text]: text, "\u0000ish": [text, { u: 1 }, {}, []], numbers: { "\u0000ish": [0, 1.5] } };
    const seen = { prompts: [], argument: undefined };
    const work = new ish.Tool("work", "Works.", { type: "object" }, (args) => ((seen.argument = args), "done"));
    let calls = 0;
    const model_handler = (request) => {
      seen.prompts.push(JSON.stringify(request.messages));
      return ++calls === 1 ? { tool_calls: [{ id: "call_1", name: "work", arguments: argument }] } : { content: text };
    };
    const result = new ish.Agent({ tools: [work], model_handler }).run(text);
    assert.equal(result.content, text);
    assert.deepEqual(seen.argument, argument, JSON.stringify(text));
    assert.ok(seen.prompts[0].includes(JSON.stringify(text).slice(1, -1)), seen.prompts[0]);
    // a response with a null member is written with a record beside the caller's metadata
    const metadata = { "\u0000ish": text, [text]: ["\u0000ish", text] };
    const handle = filled(callOp("bm25.create", {}), "handle");
    callOp("bm25.add", { handle, text: "needle", metadata });
    const found = callOp("bm25.search", { handle, query: "needle", top_k: 1 });
    assert.deepEqual(found.results[0].metadata, metadata, JSON.stringify(text));
    const held = decodeShape({ cleared: null, kept: metadata }, ["s", "A2aClearResponse"]);
    assert.equal(encode(held), JSON.stringify({ kept: metadata, cleared: null }));
  }
});

test("a callback reads its request as its declared type: an absent member is not null", () => {
  const seen = [];
  const agent = new ish.Agent({
    model_handler: () => ({ content: "done" }),
    on_lifecycle: (request) => (seen.push(request), null),
    on_event: (event) => void seen.push(event),
  });
  agent.run("hi");
  const lifecycle = seen.filter((request) => request.context !== undefined);
  const events = seen.filter((event) => event.event_type !== undefined);
  assert.ok(lifecycle.length > 0 && events.length > 0);
  // only a model_chunk request has a chunk (here the whole answer); every other one lacks the member
  assert.ok(lifecycle.some((request) => request.event === "model_chunk"));
  for (const request of lifecycle) assert.strictEqual(request.chunk, request.event === "model_chunk" ? "done" : undefined, request.event);
  for (const event of events) {
    for (const member of ["event_id", "trace_id", "session_id", "sequence", "tool_call_id", "attempt"]) assert.notStrictEqual(event[member], null, member);
  }
});

test("a property is read from what Rust keeps, and each read is the caller's own", () => {
  const folder = mkdtempSync(join(tmpdir(), "ish-property-"));
  try {
    // A skill too large to load is a warning of the control plane's start on every platform, with no link to make.
    writeFileSync(join(folder, "SKILL.md"), "x".repeat(256 * 1024 + 1));
    const server = new ish.ControlPlaneServer({ port: 0, workspace: folder, database_path: "control.sqlite3" });
    server.warnings().length = 0;
    assert.deepEqual(server.warnings().map((warning) => warning.code), ["skill_not_loaded"]);
    server.close();
    assert.throws(() => server.warnings(), (error) => error.code === "handle_closed");
  } finally {
    rmSync(folder, { recursive: true, force: true });
  }
});
