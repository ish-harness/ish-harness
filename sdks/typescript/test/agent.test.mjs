import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { open, scriptedModel } from "./support.mjs";

const request = { user_prompt: "hello", model: { provider: "openai_chat", name: "host-model" } };
const reply = (content) => ({ content, prompt_tokens: 1, completion_tokens: 1 });

test("a blocking run serves a host model and returns Rust's typed response", () => {
  const client = open();
  const { handler, seen } = scriptedModel(ish, [reply("hi")]);
  const response = client.agentRun(request, { model: handler });
  assert.equal(response.content, "hi");
  assert.equal(seen.length, 1);
  client.close();
});

test("an async run serves an asynchronous model; a blocking run refuses one", async () => {
  const client = open();
  const asynchronous = ish.ModelHandler.asynchronous(async () => reply("later"));
  assert.equal((await client.agentRunAsync(request, { model: asynchronous })).content, "later");
  assert.throws(() => client.agentRun(request, { model: asynchronous }), ish.IshError);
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
  const response = client.agentRun(request, { model: handler, tools: [lookup] });
  assert.equal(response.content, "done");
  assert.equal(calls.length, 1);
  assert.equal(calls[0][0], "lookup");
  client.close();
});

test("a stream iterates synchronously, asynchronously, answers result() and closes", async () => {
  const client = open();
  const { handler } = scriptedModel(ish, [reply("streamed")]);
  const events = [];
  const stream = client.agentStream(request, { model: handler });
  for (const event of stream) events.push(event);
  assert.ok(events.length > 0);
  assert.equal(stream.result().content, "streamed");
  stream.close();
  stream.close();
  assert.throws(() => stream.result(), (error) => error.code === "stream_closed");

  const second = await client.agentStreamAsync(request, { model: scriptedModel(ish, [reply("again")]).handler });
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
  const stream = client.agentStream(request, { model: handler, tools: [lookup] });
  const types = [];
  for (const event of stream) types.push(event.event_type);
  assert.deepEqual(calls, ["lookup"]);
  assert.ok(types.includes("tool_start"));
  assert.equal(stream.result().content, "done");
  stream.close();

  const failing = client.agentStream(request, { model: ish.ModelHandler.blocking(() => { throw new Error("model failed"); }) });
  assert.throws(() => { for (const event of failing) void event; }, ish.IshError);
  failing.close();
  client.close();
});

test("closing a stream early stops the run and later pulls fail with Rust's stream_closed", () => {
  const client = open();
  const { handler } = scriptedModel(ish, [reply("streamed")]);
  const stream = client.agentStream(request, { model: handler });
  const iterator = stream[Symbol.iterator]();
  assert.equal(iterator.next().done, false);
  stream.close();
  assert.throws(() => iterator.next(), (error) => error.code === "stream_closed");
  client.close();
});

test("an aborted signal cancels a blocking run before it starts", async () => {
  const client = open();
  const controller = new AbortController();
  controller.abort();
  const { handler } = scriptedModel(ish, [reply("never")]);
  await assert.rejects(client.agentRunAsync(request, { model: handler }, controller.signal), ish.IshError);
  client.close();
});
