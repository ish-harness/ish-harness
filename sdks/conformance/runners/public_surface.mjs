// The `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes.
import { join } from "node:path";
import { inspect } from "node:util";
import * as ish from "../../typescript/dist/index.js";
import { decodeShape } from "../../typescript/dist/runtime.js";

function refused_with_a_wait() {
  const model_config = {
    provider: "openai_chat", name: "gpt-4.1", base_url: `${process.env.ISH_CONFORMANCE_MOCK_URL}/refusing`, api_key: "conformance-test-key", retry_attempts: 1,
  };
  try {
    new ish.Agent({ model_config }).run("x");
  } catch (error) {
    if (!(error instanceof ish.errors.ModelFailureError)) throw error;
    return { code: error.code, retry_after_seconds: error.details.retry_after_seconds };
  }
  return { code: null };
}

function fleet_store_warnings(test_case) {
  const folder = test_case.storage_path || process.env.ISH_CONFORMANCE_STORAGE_DIR;
  const codes = (name) => {
    const fleet = new ish.Fleet([], { db_path: join(folder, name) });
    const found = (fleet.warnings() ?? []).map((warning) => warning.code);
    fleet.close();
    return found;
  };
  return { private: codes("private.db"), linked: codes("fleet.db") };
}

function run_claim() {
  const persistence = new ish.Persistence();
  const prepare = () => ish.Evaluation.prepareRun([{ id: "a", input: "x" }], { persistence, run_id: "run-1" });
  const abandoned = prepare();
  let claimed = false;
  try {
    prepare().close();
  } catch (error) {
    if (!(error instanceof ish.errors.IshError)) throw error;
    claimed = true;
  }
  const released = ish.Evaluation.releaseRunClaim("run-1", { persistence });
  const again = ish.Evaluation.releaseRunClaim("run-1", { persistence });
  prepare().close();
  abandoned.close();
  persistence.close();
  return { claimed, released: released.released, run_id: released.run_id, released_again: again.released, prepared_again: true };
}

async function pulls() {
  let open;
  const gate = new Promise((resolve) => (open = resolve));
  // a `model_handler` as in the other SDKs; the asynchronous forms of a run await the promise it returns
  const model_handler = async (_request, chunks) => {
    chunks.send("a");
    await gate;
    for (const text of "bcd") chunks.send(text);
    return { content: "abcd" };
  };
  const stream = await new ish.Agent({ model_handler }).streamAsync("x");
  while ((await stream.nextAsync()).event_type !== "token");
  const cancellation = new ish.Cancellation();
  const waiting = stream.nextAsync({ cancellation }).then((event) => event.data, (error) => error.code);
  cancellation.cancel();
  const cancelled = await waiting;
  const atOnce = Promise.all([stream.nextAsync(), stream.nextAsync()]);
  open();
  const events = [...(await atOnce), await stream.nextAsync()];
  while ((await stream.nextAsync()) !== undefined);
  const content = stream.result().content;
  stream.close();
  return { cancelled, texts: events.map((event) => event.data), content };
}

const codeOf = (call) => call.then(() => null, (error) => error.code);

async function debug_text_pairs() {
  const sent = { request: [{ name: "conformance-name", value: "conformance-value" }] };
  const text = inspect(decodeShape(sent, ["s", "AgentRequestLayerResponse"]), { depth: null });
  return { placeholder: text.includes("<redacted>"), name: text.includes("conformance-name"), value: text.includes("conformance-value") };
}

const NOT_UNICODE = "a\ud800b";

function failedRun(model_handler, members = {}) {
  try {
    new ish.Agent({ model_handler, ...members }).run("x");
  } catch (error) {
    return error;
  }
  return undefined;
}

function handler_errors() {
  const raising = (error) => failedRun(() => {
    throw error;
  });
  class Unreadable extends ish.errors.JobNotFoundError {
    constructor() {
      super("", { job_id: "job-7" });
      Object.defineProperty(this, "message", { get: () => { throw new Error("no text"); } });
    }
  }
  class NoMessage extends Error {}
  const mistyped = raising(new ish.errors.IshError("host refused", "interrupted", { stop_reason: 7, extra: "x" }));
  const unreadable = raising(new Unreadable());
  const unnamed = raising(new NoMessage());
  return {
    mistyped: { code: mistyped.code, details: ["extra", "stop_reason"].filter((name) => name in mistyped.rawDetails) },
    unreadable: { code: unreadable.code, job_id: unreadable.details.job_id, named: unreadable.message.includes("Unreadable") },
    no_message: { named: unnamed.message.includes("NoMessage") },
  };
}

function lone_surrogate() {
  const seen = (error) => ({ code: error.code, message: error.message });
  const answer = () => ({ content: "ok" });
  const callTheTool = ({ messages }) => (messages.at(-1).role === "tool" ? { content: "done" } : { tool_calls: [{ id: "call_1", name: "look", arguments: { a: "1" } }] });
  let request;
  try {
    new ish.Agent({ model_handler: answer }).run(NOT_UNICODE);
  } catch (error) {
    request = error;
  }
  const tool = new ish.Tool("look", "Looks.", "a: string", () => NOT_UNICODE);
  return {
    request: seen(request),
    model_answer: seen(failedRun(() => ({ content: NOT_UNICODE }))),
    tool_result: seen(failedRun(callTheTool, { tools: [tool] })),
    handler_message: failedRun(() => {
      throw new Error(NOT_UNICODE);
    }).message.includes("a\ufffdb"),
  };
}

async function model_settings() {
  const system = (text) => [{ role: "system", content: [{ type: "text", text }] }];
  const name = "openai_chat:gpt-4.1";
  const model = new ish.Model(name, { messages: system("from the constructor"), tools: [{"name": "lookup", "description": "Look up a word", "parameters": {"type": "object"}}] });
  await model.generateAsync("first");
  await model.generateAsync("second", { messages: system("from the call") });
  const started = Date.now();
  const failed = await codeOf(new ish.Model(name, { timeout: 0.5 }).generateAsync("ish-hang-until-cancelled"));
  return {
    // the provider answers after 20 seconds: only the constructor's timeout ends the call sooner
    timeout: Date.now() - started < 15000 ? failed : "late",
    model_config: await codeOf(new ish.Model(name, { model_config: { provider: "openai_chat", name: "gpt-4.1" } }).generateAsync("third")),
  };
}

async function cancelled_calls() {
  const stopModel = new ish.Cancellation();
  setTimeout(() => stopModel.cancel(), 500);
  // the asynchronous form: the timer needs the thread
  const model = await codeOf(new ish.Model("openai_chat:gpt-4.1").generateAsync("ish-hang-until-cancelled", { cancellation: stopModel }));

  const stopRun = new ish.Cancellation();
  const graph = new ish.Graph({ entry: "stop" });
  graph.addNode("stop", () => {
    stopRun.cancel();
    return {};
  });
  graph.addNode("after", () => ({}));
  graph.addEdge("stop", "after");
  graph.addEdge("after", "END");
  const workflow = new ish.Workflow("cancelled-calls");
  const run = await codeOf(workflow.runGraphAsync(graph, {}, { cancellation: stopRun }));
  graph.close();
  workflow.close();
  return { model, workflow: run };
}

function configuration_calls_nothing() {
  const called = [];
  const model_handler = ({ messages }) => {
    called.push("model");
    if (messages.at(-1).role === "tool") return { content: "done" };
    return { tool_calls: [{ id: "call_1", name: "lookup_order", arguments: { order: "A1" } }] };
  };
  const lookUp = ({ order }) => {
    called.push(`lookup_order ${order}`);
    return "shipped";
  };
  const agent = new ish.Agent({ model_handler, tools: [new ish.Tool("lookup_order", "Look up an order by its number.", "order: string", lookUp)] });
  const { tools, models } = agent.configuration();
  const beforeTheRun = [...called];
  agent.run("Find order A1.");
  return { tools, models, called: beforeTheRun, called_by_a_run: called };
}

function failing_storage_close() {
  let closes = 0;
  const store = new ish.Persistence({
    storage: () => ({}),
    storage_close: () => {
      closes += 1;
      throw new Error("disk close failed");
    },
  });
  let answer = {};
  try {
    store.close();
  } catch (error) {
    answer = { code: error.code, message: error.message };
  }
  try {
    store.flush();
  } catch (error) {
    answer.after_close = error.code;
  }
  store.close();
  return { ...answer, closed_again: true, close_calls: closes };
}

function duplicate_function_names() {
  const listing = { jsonrpc: "2.0", id: 1, method: "tools/list" };
  const run = new ish.Tool("run", "Run.", "prompt: string", () => "done");
  const worker = new ish.Subagent("worker", "Works.", () => "done");
  const refusal = (call) => {
    try {
      call();
    } catch (error) {
      return [error.code, error.message];
    }
    return null;
  };
  const server = new ish.McpServer();
  const mcp = refusal(() => server.handle(listing, [run, run]));
  const registered = server.handle(listing, [run]).result.tools.length;
  return {
    http_server: refusal(() => new ish.HttpServer([run, run], { port: 0 })),
    fleet: refusal(() => new ish.Fleet([worker, worker])),
    reserved_subagent: refusal(() => new ish.Fleet([new ish.Subagent("__ish_cancel", "Works.", () => "done")])),
    a2a_router: refusal(() => new ish.A2aRouter().send({ sender: "client", recipient: "run", payload: {} }, [run, run])),
    mcp_server: mcp,
    registered_after: registered,
  };
}

function storage_without_close() {
  const store = new ish.Persistence({ storage: () => ({}) });
  store.close();
  const answer = {};
  try {
    store.flush();
  } catch (error) {
    answer.after_close = error.code;
  }
  store.close();
  return { ...answer, closed_again: true };
}

const PROBES = { duplicate_function_names, storage_without_close, refused_with_a_wait, fleet_store_warnings, run_claim, pulls, model_settings, debug_text_pairs, handler_errors, lone_surrogate, cancelled_calls, configuration_calls_nothing, failing_storage_close };

export const public_surface = (test_case) => PROBES[test_case.probe](test_case);
