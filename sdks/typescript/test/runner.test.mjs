// A Runner runs agent.run with its typed options under the run's own fields, in every form; the behaviour is Rust's.
import assert from "node:assert/strict";
import test from "node:test";
import { Runner } from "../dist/index.js";
import { hostModel } from "./fixtures/host-model.mjs";

const reply = (content) => ({ content, tool_calls: [], prompt_tokens: 1, completion_tokens: 1 });
const answers = (content) => ({ options: { name: "host" }, generate: async () => reply(content) });

test("a Runner runs, streams and closes", async () => {
  const runner = new Runner({ model_provider: hostModel(answers("done")), max_turns: 3 });
  runner.sourceData = { k: "v" };
  const run = { agent_name: "runner-agent", system_prompt: "sys", user_prompt: "go" };
  const result = await runner.runAsync(run);
  assert.equal(result.content, "done");
  assert.ok(result.trace_id);
  assert.equal(runner.currentHistory.length, result.history.length);
  let events = 0;
  for await (const _event of runner.streamAsync(run)) events += 1;
  assert.ok(events > 0);
  await runner.close();
  assert.throws(() => runner.run(run), /closed/);
});

test("a Runner refuses a primitive it cannot serve", () => {
  assert.throws(() => new Runner({ primitives: { x: 1 } }), { code: "invalid_argument", message: /primitive 'x' must be a Tool, SubagentDefinition, HostSubagent or Subagent, not number/ });
});

test("a Runner calls the lifecycle hook of its options", async () => {
  const events = [];
  const runner = new Runner({ model_provider: hostModel(answers("done")), lifecycle: async (request) => { events.push(request.event); } });
  const result = await runner.runAsync({ user_prompt: "go" });
  assert.equal(result.content, "done");
  assert.ok(events.length > 0);
  await runner.close();
});
