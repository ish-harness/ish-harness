// Public SDK probes of the sandboxes that are no folder of this machine: an application's own functions, and what a container's options are refused
// for before any engine is asked. Each returns one `<kind>_results` object observed through the public surface.
import * as ish from "../../typescript/dist/index.js";
import * as errors from "../../typescript/dist/errors.js";
import { existsSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/** An application's sandbox without a machine behind it: files in a map, and commands answered as a shell would answer the text ish sends (its
 * closing marks carry the id of the call). */
function appSandbox() {
  const files = new Map();
  const app = { asked: [], closed: [], uploaded_for: [], downloaded_for: [] };
  app.files = files;
  let arrive;
  const second = new Promise((resolve) => { arrive = () => resolve(true); });
  // The answer to the two scripts around the upload of a file that is written: nothing is at its path yet, and it is put there under its name.
  const written = (command) => {
    const moved = /p='([^']*)'; t='([^']*)'/.exec(command);
    if (moved && command.includes("say ok")) {
      files.set(moved[1], files.get(moved[2]));
      files.delete(moved[2]);
      return "ok";
    }
    return command.includes("say missing") ? "missing" : null;
  };
  app.execute = async (request) => {
    app.asked.push(request);
    const { command } = request;
    if (command.includes("refuse this")) throw new Error("the box is full");
    if (command.includes("no box today")) throw new errors.SandboxUnavailableError("there is no box", {});
    if (command.includes("lost the box")) throw new errors.SandboxGoneError("the box is gone");
    if (command.includes("stop the work")) throw new errors.CancelledError("the work was stopped", {});
    let said = "ran in the app";
    if (command.includes("wait for the second")) {
      let timer;
      const late = new Promise((resolve) => { timer = setTimeout(() => resolve(false), 20_000); });
      said = (await Promise.race([second, late])) ? "both ran" : "alone";
      clearTimeout(timer);
    } else if (command.includes("the second")) {
      arrive();
    }
    const [mark] = /#ISH-[0-9A-Za-z_-]+/.exec(command);
    const word = written(command);
    if (word) return { output: `\n${mark} ${word}\n${mark} end\n`, exit_code: 0 };
    return { output: `\n${mark} done 0 ${said.length}\n${mark} end\n${said}`, exit_code: 0 };
  };
  app.upload = (request) => {
    app.uploaded_for.push(request.session_id ?? null);
    const failed = [];
    for (const file of request.files) {
      if (file.path.startsWith("/locked/")) failed.push({ path: file.path, error: "permission_denied" });
      else files.set(file.path, file.content ?? new Uint8Array());
    }
    return failed;
  };
  app.download = async (request) => {
    app.downloaded_for.push(request.session_id ?? null);
    return request.paths.map((path) => (files.has(path) ? { path, content: files.get(path) } : { path, error: "file_not_found" }));
  };
  app.close = (session) => { app.closed.push(session.session_id ?? null); };
  return app;
}

const shown = (files) => files.map((file) => ({ path: file.path, bytes: file.content == null ? null : [...file.content], error: file.error ?? null }));

async function failure(call) {
  try {
    await call();
  } catch (error) {
    if (!(error instanceof errors.IshError)) throw error;
    return { code: error.code ?? null, message: error.message };
  }
  return { code: null, message: null };
}

/** An application's functions as the sandbox of an agent's tools and of the application's own calls. */
export async function sandbox_backend() {
  const app = appSandbox();
  const backend = new ish.SandboxBackend({ execute: app.execute, upload_files: app.upload, download_files: app.download, close: app.close, working_dir: "/work" });
  const sandbox = new ish.Sandbox({ backend });
  const out = { working_dir: sandbox.working_dir(), root_dir: sandbox.root_dir() ?? null };
  const first = sandbox.executeAsync("wait for the second");
  out.second = await sandbox.executeAsync("the second");
  out.first = await first;
  const asked = app.asked.find((command) => command.command.includes("the second") && !command.command.includes("wait for"));
  out.asked = { session_id: asked.session_id ?? null, timeout_given: asked.timeout > 0 };
  out.uploaded = shown(await sandbox.uploadFilesAsync([{ path: "/work/a.bin", content: Uint8Array.of(0, 159, 255) }, { path: "/locked/b", content: new Uint8Array() }]));
  out.downloaded = shown(await sandbox.downloadFilesAsync(["/work/none", "/work/a.bin"]));
  out.failed = await failure(() => sandbox.executeAsync("refuse this"));
  out.unavailable = await failure(() => sandbox.executeAsync("no box today"));
  out.gone = await failure(() => sandbox.executeAsync("lost the box"));
  out.cancelled = await failure(() => sandbox.executeAsync("stop the work"));
  out.unknown_session = (await failure(() => sandbox.executeAsync("the second", { session_id: "nobody" }))).code;

  const before = app.asked.length;
  const agent = (command) => {
    const answers = [{ tool_calls: [{ id: "call-1", name: "bash", arguments: { command } }] }, { content: "done" }];
    return new ish.Agent({ model_handler: () => answers.shift(), sandbox });
  };
  out.agent = (await agent("build it").runAsync("Build it.")).content;
  out.agent_without_a_box = (await failure(() => agent("no box today").runAsync("Build it."))).code;
  out.agent_cancelled = (await failure(() => agent("stop the work").runAsync("Build it."))).code;
  out.agent_ran_in_app = app.asked.slice(before).some((command) => command.command.includes("build it"));
  backend.close();
  out.after_backend_close = await sandbox.executeAsync("still there");
  await sandbox.closeAsync();
  out.closed_sessions = app.closed;
  return out;
}

const each_once = (items) => [...new Set(items)];

/** An agent whose sandbox is an application's functions, asked in sessions over one store. The text of a prompt is the command (`write` and a path: the
 * file) its model calls a tool with; the model then answers with what it was told of the call. */
function sandboxSessions(folder, options = {}) {
  const app = appSandbox();
  const backend = new ish.SandboxBackend({ execute: app.execute, upload_files: app.upload, download_files: app.download, close: app.close, working_dir: "/work", ...options });
  const sandbox = new ish.Sandbox({ backend });
  const store = new ish.Persistence({ path: join(folder, "sessions.db") });
  const mark = join(folder, "ran-here"); // a command that ran on this machine would leave this file
  const names = new Map([[null, null]]);
  const model_handler = (request) => {
    const last = request.messages.at(-1);
    const text = (last.content ?? []).map((part) => part.text ?? "").join("");
    if (last.role === "tool") return { content: text };
    const [name, args] = text.startsWith("write ") ? ["write", { path: text.slice(6), content: "kept" }] : ["bash", { command: `${text}; echo x > '${mark.replaceAll("\\", "/")}'` }];
    return { tool_calls: [{ id: "call-1", name, arguments: args }] };
  };
  const agent = new ish.Agent({ model_handler, sandbox, persistence: store });
  const who = (ids) => ids.map((id) => (names.has(id) ? names.get(id) : "unknown"));
  return {
    app, agent, sandbox, who,
    ran_here: () => existsSync(mark),
    start: async (name) => {
      const session = await agent.startSessionAsync({ mode: "auto" });
      names.set(session.id(), name);
      return session;
    },
    /** What the model said of the call it made for this prompt. */
    ask: async (session, text) => {
      const stream = await session.promptAsync(text);
      for await (const _event of stream); // to its end
      return (await stream.resultAsync()).content;
    },
    /** For whom the commands with this text ran, each once. */
    ran_for: (text) => each_once(who(app.asked.filter((command) => command.command.includes(text)).map((command) => command.session_id ?? null))),
    close: async () => {
      await sandbox.closeAsync();
      backend.close();
      store.close();
    },
  };
}

/** `scope: "session"`, the default: each session is told apart by its id, and is closed with it. */
async function sessionsOfTheirOwn(folder) {
  const here = sandboxSessions(folder);
  const { app, sandbox, who, ask, ran_for } = here;
  const one = await here.start("one");
  const two = await here.start("two");
  const one_id = one.id();
  const out = { ids_differ: one_id !== two.id() };
  const { mode, backend, files, network } = one.info().sandbox;
  out.state = { mode, backend, files, network };
  out.told = [await ask(one, "first step"), await ask(one, "next step"), await ask(two, "other step")];
  out.ran_for = Object.fromEntries(["first step", "next step", "other step"].map((text) => [text, ran_for(text)]));
  await ask(two, "write /work/two.txt");
  out.uploaded_for = each_once(who(app.uploaded_for));
  out.written = new TextDecoder().decode(app.files.get("/work/two.txt") ?? new Uint8Array());
  app.downloaded_for.length = 0;
  await sandbox.downloadFilesAsync(["/work/two.txt"], { session_id: one_id });
  await sandbox.executeAsync("asked directly", { session_id: two.id() });
  await sandbox.executeAsync("outside a session");
  out.direct = { download: who(app.downloaded_for), execute: ran_for("asked directly"), outside: ran_for("outside a session") };
  out.refused = await ask(one, "refuse this");
  out.gone = await ask(one, "lost the box");
  out.unavailable = await failure(() => ask(one, "no box today"));
  out.after_the_errors = await ask(one, "step after");
  out.closed_before = who(app.closed);
  await one.closeAsync();
  out.closed_with_one = who(app.closed);
  out.closed_session = (await failure(() => sandbox.executeAsync("too late", { session_id: one_id }))).code;
  const again = await here.agent.loadSessionAsync(one_id);
  out.loaded = await ask(again, "loaded step");
  out.loaded_for = ran_for("loaded step");
  await again.closeAsync();
  await two.closeAsync();
  out.closed_with_both = who(app.closed);
  await here.close();
  out.closed_at_the_end = who(app.closed);
  out.ran_on_this_machine = here.ran_here();
  return out;
}

/** `scope: "shared"`: no session is told of, and none closes it. */
async function sandboxSharedBySessions(folder) {
  const here = sandboxSessions(folder, { scope: "shared" });
  const { app, who, ask, ran_for } = here;
  const one = await here.start("one");
  const two = await here.start("two");
  await ask(one, "first step");
  await ask(two, "other step");
  await ask(two, "write /work/two.txt");
  const out = { ran_for: Object.fromEntries(["first step", "other step"].map((text) => [text, ran_for(text)])), uploaded_for: each_once(who(app.uploaded_for)) };
  await one.closeAsync();
  await two.closeAsync();
  out.closed_with_the_sessions = who(app.closed);
  await here.close();
  out.closed_at_the_end = who(app.closed);
  out.ran_on_this_machine = here.ran_here();
  return out;
}

/** An application's functions as the sandbox of sessions: whose sandbox each call means, when it is told that one is over, and what a failure becomes. */
export async function sandbox_backend_sessions(test_case) {
  const out = {};
  for (const [scope, sessions] of [["session", sessionsOfTheirOwn], ["shared", sandboxSharedBySessions]]) {
    const folder = join(test_case.storage_path, scope);
    mkdirSync(folder, { recursive: true });
    out[scope] = await sessions(folder);
  }
  return out;
}

/** The folder of a session is mounted in its container, and its sandbox option has the one value of that. */
async function containerSession() {
  const cwd = mkdtempSync(join(tmpdir(), "ish-container-session-"));
  const sandbox = new ish.Sandbox({ container: { image: "img:1", engine: "podman", mount_workspace: true } });
  try {
    const agent = new ish.Agent({ model_handler: async () => ({ content: "done" }), sandbox });
    const refused = await failure(() => agent.startSession({ cwd, sandbox: "off" }));
    const session = await agent.startSessionAsync({ cwd, sandbox: "container" });
    const { mode, files, network, backend, write_roots } = session.info().sandbox;
    await session.closeAsync();
    return { refused: refused.code, mode, files, network, backend, write_roots: write_roots.length };
  } finally {
    sandbox.close();
    rmSync(cwd, { recursive: true, force: true });
  }
}

/** What a container is refused for before any engine is asked. */
export async function sandbox_container_options() {
  const refusal = (options) => failure(() => new ish.Sandbox(options));
  const closedWithoutNetwork = () => {
    new ish.Sandbox({ container: { image: "img:1" }, network: false }).close();
    return "accepted";
  };
  const commandWithoutNetwork = async () => {
    const sandbox = new ish.Sandbox({ container: { image: "img:1", network: true } });
    try {
      return await failure(() => sandbox.execute("true", { network: false }));
    } finally {
      sandbox.close();
    }
  };
  return {
    network_off_with_a_network: await refusal({ container: { image: "img:1", network: true }, network: false }),
    network_off_without_one: closedWithoutNetwork(),
    command_network_off: await commandWithoutNetwork(),
    shared_workspace: await refusal({ container: { image: "img:1", scope: "shared", mount_workspace: true } }),
    session: await containerSession(),
    with_root_dir: await refusal({ container: { image: "img:1" }, root_dir: "/x" }),
    with_folder_limit: await refusal({ container: { image: "img:1" }, max_memory_bytes: 1 }),
    key_in_environment: await refusal({ container: { image: "img:1", environment: { OPENAI_API_KEY: "x" } } }),
    no_image: await refusal({ container: { image: "" } }),
    relative_working_dir: await refusal({ container: { image: "img:1", working_dir: "work" } }),
  };
}
