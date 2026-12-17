import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { locateLibrary } from "../dist/native.js";
import { decodeShape, openEnvelope, report, unsetNulls } from "../dist/runtime.js";
import { handlers, open, scriptedModel } from "./support.mjs";

const request = { user_prompt: "hello", model: { provider: "openai_chat", name: "host-model" } };
const reply = (content) => ({ content, prompt_tokens: 1, completion_tokens: 1 });

test("open struct extra bag flattens on encode and collects unknown keys on decode", () => {
  const wire = unsetNulls({ name: "ep", extra: { custom_flag: 42 } }, ["s", "A2aEndpointRegisterRequest"]);
  assert.deepEqual(wire, { name: "ep", custom_flag: 42 });
  assert.equal("extra" in wire, false);

  const decoded = decodeShape({ name: "ep", custom_flag: 42, other: null }, ["s", "A2aEndpointRegisterRequest"]);
  assert.deepEqual(decoded, { name: "ep", extra: { custom_flag: 42, other: null } });
});

test("closed struct drops unknown keys on decode", () => {
  const decoded = decodeShape({ handle: "h1", unknown_field: 123 }, ["s", "A2aCreateResponse"]);
  assert.deepEqual(decoded, { handle: "h1" });
  assert.equal("unknown_field" in decoded, false);
});

test("union variant decoding validates via Rust and rejects unknown variants with decode_failed", () => {
  const ok = decodeShape({ op: "get", collection: "c", key: "k" }, ["u", "StorageRequest"]);
  assert.deepEqual(ok, { op: "get", collection: "c", key: "k" });

  assert.throws(
    () => decodeShape({ op: "not_a_variant" }, ["u", "StorageRequest"]),
    (error) => error instanceof ish.IshError && error.code === "decode_failed",
  );
});

test("decodeShape rejects null, wrong scalar/container types, and non-string enums with decode_failed", () => {
  assert.throws(() => decodeShape(null, ["s", "AgentRunResponse"]), (e) => e instanceof ish.IshError && e.code === "decode_failed");
  assert.throws(() => decodeShape({ content: 123 }, ["s", "AgentRunResponse"]), (e) => e instanceof ish.IshError && e.code === "decode_failed");
  assert.throws(() => decodeShape("not-a-list", ["l", "s"]), (e) => e instanceof ish.IshError && e.code === "decode_failed");
  assert.throws(() => decodeShape({ provider: 42 }, ["s", "ModelConfig"]), (e) => e instanceof ish.IshError && e.code === "decode_failed");
});

test("stream spawns on open so close() without next() releases cleanly", async () => {
  const client = open();
  const s1 = client.agentStream(request, handlers({ model: scriptedModel(ish, [reply("direct")]).handler }));
  s1.close();

  const s2 = await client.agentStreamAsync(request, handlers({ model: scriptedModel(ish, [reply("direct-async")]).handler }));
  await s2.closeAsync();
  client.close();
});

test("stream errors keep host callback cause in next(), nextAsync(), result(), and resultAsync()", async () => {
  const client = open();
  const failing = () => ish.ModelHandler.blocking(() => { throw new Error("boom"); });

  const s1 = client.agentStream(request, handlers({ model: failing() }));
  assert.throws(() => s1.next(), (e) => e instanceof ish.IshError && e.cause?.message === "boom");
  s1.close();

  const s2 = await client.agentStreamAsync(request, handlers({ model: failing() }));
  await assert.rejects(s2.nextAsync(), (e) => e instanceof ish.IshError && e.cause?.message === "boom");
  await s2.closeAsync();

  const s3 = client.agentStream(request, handlers({ model: failing() }));
  assert.throws(() => { while (s3.next() !== undefined) {} s3.result(); }, (e) => e instanceof ish.IshError && e.cause?.message === "boom");
  s3.close();

  const s4 = await client.agentStreamAsync(request, handlers({ model: failing() }));
  await assert.rejects(async () => { while ((await s4.nextAsync()) !== undefined) {} await s4.resultAsync(); }, (e) => e instanceof ish.IshError && e.cause?.message === "boom");
  await s4.closeAsync();
  client.close();
});

test("errors: openEnvelope returns null when data absent, typed error with null details has {}, and report includes type", () => {
  assert.strictEqual(openEnvelope('{"ok":true}'), null);
  const err = new ish.ApprovalRequiredError("msg", null);
  assert.deepEqual(err.details, {});
  const parsed = JSON.parse(report(new ish.InvalidArgumentError("bad")));
  assert.equal(parsed.type, "InvalidArgument");
  assert.equal(parsed.code, "invalid_argument");
});

test("locateLibrary rejects NUL byte with nul_byte and openAsync/closeAsync run via offload", async () => {
  assert.throws(() => locateLibrary("bad\0path"), (e) => e instanceof ish.IshError && e.code === "nul_byte");
  const client = await ish.IshClient.openAsync({});
  const ver = await client.abiVersionAsync();
  assert.equal(typeof ver.major, "number");
  await client.closeAsync();
  assert.equal(client.isClosed(), true);
});

test("typed integer fields decode as number within 2^53-1, exact bigint beyond, and reject non-integers", () => {
  const client = open();
  for (const small of [0, 9007199254740991, -9007199254740991]) {
    const got = client.runnerOptionsValidate({ worker_id: small }).worker_id;
    assert.equal(typeof got, "number");
    assert.strictEqual(got, small);
  }
  for (const big of [9007199254740993n, 9223372036854775807n, -9223372036854775808n]) {
    const got = client.runnerOptionsValidate({ worker_id: big }).worker_id;
    assert.equal(typeof got, "bigint");
    assert.strictEqual(got, big);
  }
  assert.throws(
    () => client.runnerOptionsValidate({ worker_id: 1.5 }),
    (e) => e instanceof ish.IshError && e.code === "unclassified_error",
  );
  assert.throws(
    () => decodeShape({ valid: true, worker_id: "not-int" }, ["s", "RunnerOptionsValidateResponse"]),
    (e) => e instanceof ish.IshError && e.code === "decode_failed",
  );
  client.close();
});
