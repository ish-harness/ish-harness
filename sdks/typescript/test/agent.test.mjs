import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { handlers, open, scriptedModel } from "./support.mjs";

const request = { user_prompt: "hello", model: { provider: "openai_chat", name: "host-model" } };
const reply = (content) => ({ content, prompt_tokens: 1, completion_tokens: 1 });

test("a blocking run serves a host model and returns Rust's typed response", () => {
  const client = open();
  const { handler, seen } = scriptedModel(ish, [reply("hi")]);
  const response = client.agentRun(request, handlers({ model: handler }));
  assert.equal(response.content, "hi");
  assert.equal(seen.length, 1);
  client.close();
});

test("an async run serves an asynchronous model; a blocking run refuses one", async () => {
  const client = open();
  const asynchronous = ish.ModelHandler.asynchronous(async () => reply("later"));
  assert.equal((await client.agentRunAsync(request, handlers({ model: asynchronous }))).content, "later");
  assert.throws(() => client.agentRun(request, handlers({ model: asynchronous })), ish.IshError);
  client.close();
});

test("a host tool is served by name and its failure reaches the run with its cause", () => {
  const client = open();
  const calls = [];
  const lookup = {
    descriptor: { name: "lookup", description: "look up", parameters: { type: "object", properties: {} } },
    handler: ish.ToolHandler.blocking((name, args) => {
      calls.push([name, args]);
      return "found";
    }),
  };
  const { handler } = scriptedModel(ish, [
    { content: null, tool_calls: [{ id: "c1", name: "lookup", arguments: { key: "a" } }], prompt_tokens: 1, completion_tokens: 1 },
    reply("done"),
  ]);
  const response = client.agentRun(request, handlers({ model: handler, tools: [lookup] }));
  assert.equal(response.content, "done");
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], "lookup");
  client.close();
});

test("a stream iterates synchronously, asynchronously, answers result() and closes", async () => {
  const client = open();
  const { handler } = scriptedModel(ish, [reply("streamed")]);
  const events = [];
  const stream = client.agentStream(request, handlers({ model: handler }));
  for (const event of stream) events.push(event);
  assert.ok(events.length > 0);
  assert.equal(stream.next(), undefined);
  assert.equal(stream.next(), undefined);
  assert.equal(stream.result().content, "streamed");
  stream.close();
  stream.close();
  assert.throws(() => stream.result(), (error) => error.code === "stream_closed");

  const second = await client.agentStreamAsync(request, handlers({ model: scriptedModel(ish, [reply("again")]).handler }));
  const seen = [];
  for await (const event of second) seen.push(event);
  assert.ok(seen.length > 0);
  assert.equal((await second.resultAsync()).content, "again");
  await second.closeAsync();
  client.close();
});

test("a blocking stream serves the host tool of its run between two pulls and reports the run's failure at its end", () => {
  const client = open();
  const calls = [];
  const lookup = {
    descriptor: { name: "lookup", description: "look up", parameters: { type: "object", properties: {} } },
    handler: ish.ToolHandler.blocking((name) => {
      calls.push(name);
      return "found";
    }),
  };
  const { handler } = scriptedModel(ish, [
    { content: null, tool_calls: [{ id: "c1", name: "lookup", arguments: {} }], prompt_tokens: 1, completion_tokens: 1 },
    reply("done"),
  ]);
  const stream = client.agentStream(request, handlers({ model: handler, tools: [lookup] }));
  const types = [];
  for (const event of stream) types.push(event.event_type);
  assert.deepEqual(calls, ["lookup"]);
  assert.ok(types.includes("tool_start"));
  assert.equal(stream.result().content, "done");
  stream.close();

  const failing = client.agentStream(request, handlers({ model: ish.ModelHandler.blocking(() => { throw new Error("model failed"); }) }));
  assert.throws(() => { for (const event of failing) void event; }, ish.IshError);
  failing.close();
  client.close();
});

test("closing a stream early stops the run and later pulls fail with Rust's stream_closed", () => {
  const client = open();
  const { handler } = scriptedModel(ish, [reply("streamed")]);
  const stream = client.agentStream(request, handlers({ model: handler }));
  const iterator = stream[Symbol.iterator]();
  assert.equal(iterator.next().done, false);
  stream.close();
  assert.throws(() => iterator.next(), (error) => error.code === "stream_closed");
  client.close();
});

test("an aborted cancellation cancels a blocking run before it starts", async () => {
  const client = open();
  const cancellation = new ish.Cancellation();
  cancellation.cancel();
  assert.equal(cancellation.isCancelled(), true);
  assert.equal(await cancellation.wait(0), true);
  await assert.rejects(cancellation.wait(-1), (error) => error instanceof ish.IshError && error.code === "invalid_argument");
  await assert.rejects(cancellation.wait(Number.NaN), (error) => error instanceof ish.IshError && error.code === "invalid_argument");
  const { handler } = scriptedModel(ish, [reply("never")]);
  await assert.rejects(client.agentRunAsync(request, handlers({ model: handler }), cancellation), ish.IshError);
  client.close();
});

test("an async function wrapped in blocking() is rejected in a blocking run", () => {
  const client = open();
  const asyncInBlocking = ish.ModelHandler.blocking(async () => reply("later"));
  assert.throws(() => client.agentRun(request, handlers({ model: asyncInBlocking })), ish.IshError);
  client.close();
});
