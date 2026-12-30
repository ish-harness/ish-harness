import assert from "node:assert/strict";
import { test } from "node:test";
import * as ish from "../dist/index.js";

test("a closed skill catalog of a tool is handle_closed", () => {
  const catalog = new ish.Skills();
  catalog.close();
  const tool = new ish.Tool("shut", "d", "city: string", () => "x", { requires_skill: "deploy", skills: catalog });
  const agent = new ish.Agent({ tools: [tool], model_handler: () => ({ content: "done" }) });
  assert.throws(() => agent.run("x"), { code: "handle_closed" });
});

test("the agent's closed handle is reported before the run's", () => {
  const [context, catalog] = [new ish.Context(), new ish.Skills()];
  context.close();
  catalog.close();
  const agent = new ish.Agent({ context, model_handler: () => ({ content: "done" }) });
  assert.throws(() => agent.run("x", { skills: catalog }), { code: "handle_closed", message: /Context is closed/ });
});
