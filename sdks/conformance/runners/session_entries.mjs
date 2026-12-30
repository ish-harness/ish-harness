// The case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or acp).
//
// run.py is the client of all three (see session_entries.py). `http` prints the port of `Agent.serveHttp` and serves until standard
// input ends; `acp` is `Agent.serveAcp`; `sdk` runs the calls that arrive as JSON lines on standard input, one line of answer each.
// An agent with functions of its own (`tools`) needs the event loop while a call waits: its calls are the asynchronous ones. Every
// other case makes the synchronous ones, so that both forms of a method are run.
import { readSync, writeSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
import * as ish from "../../typescript/dist/index.js";
import { IshError } from "../../typescript/dist/errors.js";
import { Observed } from "./typescript_sessions.mjs";

/** Calls `method` of `object` in the form the case needs. */
const caller = (asynchronous) => (object, method, ...args) => object[asynchronous ? `${method}Async` : method](...args);

function sdk_calls(agent, on) {
  let session, events, turn;
  const opened = async (starting, after = 0) => {
    session = await starting;
    events = await on(session, "events", { after_sequence: after });
    return session.id();
  };
  return {
    enqueue_parts: (call) => on(session, "enqueue", call.parts, { message_id: call.message_id }),
    resend_queued: async (call) => {
      const read = (await on(session, "queue")).messages[0].parts;
      const parts = [{ ...read[0], text: call.text }, ...read.slice(1)];
      const updated = await on(session, "updateQueued", call.message_id, { parts });
      return { queued: read, updated: updated.parts };
    },
    resend_restored: async () => {
      const last = (await on(session, "checkpoints")).checkpoints[0].checkpoint_id;
      const prompt = (await on(session, "restoreCheckpoint", last, "conversation")).conversation.prompt;
      const stream = await on(session, "promptParts", prompt);
      let started;
      let event;
      while ((event = await on(stream, "next"))) if (event.event_type === "turn_start") started = event.data.prompt;
      return { restored: prompt, started };
    },
    update_parts: (call) => on(session, "updateQueued", call.message_id, { parts: call.parts }),
    prompt_parts: (call) => on(session, "promptParts", call.parts),
    typed_prompts: async (call) => {
      await opened(on(agent, "loadSession", call.session_id), 0);
      let event;
      do event = await on(events, "next"); while (event.kind !== "turn_start");
      const read = (data) => /** @type {import("../../typescript/dist/types.js").TurnStart} */ (data).prompt;
      const answer = { stored: read(event.payload), later: read(call.later) };
      await on(session, "close");
      return answer;
    },
    start: ({ do: _name, ...options }) => opened(on(agent, "startSession", options)),
    load: (call) => {
      const options = call.mcp_servers === undefined ? [] : [{ mcp_servers: call.mcp_servers }];
      return opened(on(agent, "loadSession", call.session_id, ...options), call.after_sequence);
    },
    event: () => on(events, "next"),
    prompt: async (call) => { turn = await on(session, "prompt", call.text); },
    turn_event: () => on(turn, "next"),
    cancel: () => on(session, "cancel"),
    answer_permission: (call) => on(session, "answerPermission", call.request_id, call.option_id),
    set_mode: (call) => on(session, "setMode", call.mode),
    set_config: (call) => on(session, "setConfig", call.key, call.value),
    answer_question: (call) => on(session, "answerQuestion", call.request_id, { selected: call.selected, text: call.text }),
    answer_plan: (call) => on(session, "answerPlan", call.request_id, call.decision, { mode: call.mode, text: call.text }),
    restore_checkpoint: (call) => on(session, "restoreCheckpoint", call.checkpoint_id, call.restore),
    clear_checkpoint_files: () => on(session, "clearCheckpointFiles"),
    enqueue: (call) => on(session, "enqueue", [{ type: "text", text: call.text }], { delivery: call.delivery, message_id: call.message_id }),
    rules: () => on(session, "rules"),
    delete_rule: (call) => on(session, "deleteRule", call.rule_id),
    add_folder: (call) => on(session, "registerFolder", call.path),
    set_trust: (call) => on(session, "setTrust", call.path, call.decision, call.content_hash),
    config: () => on(session, "config"),
    jobs: () => on(session, "jobs"),
    end_job: (call) => on(session, "endJob", call.job_id),
    set_title: (call) => on(session, "setTitle", call.title),
    compact: (call) => on(session, "compact", { instructions: call.instructions }),
    job_output: (call) => on(session, "jobOutput", call.job_id, { position: 0 }),
    history: ({ do: _name, ...page }) => on(session, "history", page),
    search: (call) => on(agent, "searchSessions", call.query),
    fork: async ({ do: _name, ...at }) => {
      const source = session;
      const copy = await opened(on(source, "fork", at));
      await on(source, "close");
      return copy;
    },
    close: () => on(session, "close"),
  };
}

function say(value) {
  writeSync(1, `${JSON.stringify(value)}\n`);
}

/** The lines of standard input, each read when it is asked for. */
function* read_lines() {
  const chunk = Buffer.alloc(65536);
  let held = Buffer.alloc(0);
  while (true) {
    const end = held.indexOf(10);
    if (end >= 0) {
      yield held.subarray(0, end).toString("utf8");
      held = held.subarray(end + 1);
      continue;
    }
    const read = readSync(0, chunk, 0, chunk.length, null);
    if (read === 0) return;
    held = Buffer.concat([held, chunk.subarray(0, read)]);
  }
}

export async function run_session_entries(test_case) {
  let secret_masker;
  if (test_case.secret !== undefined) {
    secret_masker = new ish.SecretMasker();
    secret_masker.register(test_case.secret);
  }
  const functions = new Observed(test_case);
  const asynchronous = test_case.tools !== undefined;
  const on = caller(asynchronous);
  let skills;
  if (test_case.skills !== undefined) {
    skills = new ish.Skills();
    for (const skill of test_case.skills) {
      skills.register(skill.name, skill.content, { description: skill.description });
    }
  }
  const agent = new ish.Agent({
    name: "conformance-session",
    instructions: "answer briefly",
    ...(test_case.model !== undefined
      ? { model_handler: (request) => functions.model(request) }
      : { model_config: { provider: "openai_chat", name: "gpt-4.1", ...(test_case.keyless ? {} : { base_url: process.env.ISH_CONFORMANCE_MOCK_URL, api_key: "conformance-test-key" }) } }),
    persistence: new ish.Persistence({ path: join(test_case.storage_path, "sessions.db") }),
    sandbox: new ish.Sandbox({ root_dir: test_case.workspace }),
    plan: new ish.Plan(),
    context_window_tokens: test_case.context_window_tokens,
    max_tool_result_chars: test_case.max_tool_result_chars,
    tools: (test_case.tools ?? []).map((tool) => functions.tool(tool)),
    secret_masker,
    skills,
    subagent_definitions: test_case.subagent_definitions,
  });
  if (test_case.entry === "acp") {
    await on(agent, "serveAcp", { settings_files: test_case.settings_files, auth_env_names: test_case.auth_env_names });
    return;
  }
  const lines = asynchronous ? createInterface({ input: process.stdin }) : read_lines();
  if (test_case.entry === "http") {
    const server = await on(agent, "serveHttp", { allow_session_cwd: true, allow_stdio_mcp_servers: true, auth_token: "conformance" });
    say({ port: server.address().port });
    for await (const _line of lines);
    await on(server, "close");
    return;
  }
  const calls = sdk_calls(agent, on);
  for await (const line of lines) {
    const call = JSON.parse(line);
    try {
      say({ ok: await calls[call.do](call) ?? null });
    } catch (error) {
      if (!(error instanceof IshError)) throw error;
      say({ code: error.code, error: error.message });
    }
  }
}
