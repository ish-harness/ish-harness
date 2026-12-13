// AgentHttpServer is a handle over the Rust HTTP server (Rust owns the socket): these tests drive the real socket. Admission
// from the request head before any body byte is read, the default handler deadline, the events keepalive, approvals,
// streams, client disconnects, Rust's defaults and an idempotent stop.
import assert from "node:assert/strict";
import { connect } from "node:net";
import test from "node:test";
import { Agent, AgentHttpServer, ApprovalRequiredError, IshClient } from "../dist/index.js";
import { hostModel } from "./fixtures/host-model.mjs";

/** The status line answered to a request head alone (the body is never sent), and the milliseconds it took. */
function head(port, text) {
  return new Promise((resolve, reject) => {
    const started = Date.now();
    const socket = connect(port, "127.0.0.1", () => socket.write(text));
    let data = "";
    socket.setTimeout(3000, () => { socket.destroy(); reject(new Error(`no answer: ${data}`)); });
    socket.on("data", (chunk) => {
      data += chunk.toString("latin1");
      if (data.includes("\r\n")) { socket.destroy(); resolve([data.split("\r\n")[0], Date.now() - started]); }
    });
    socket.on("error", reject);
  });
}

const never = (signal) => new Promise((_, reject) => signal.addEventListener("abort", () => reject(new Error("aborted")), { once: true }));

const agent = {
  run: async () => { throw new Error("an unadmitted request reached the handler"); },
  async *events(_topic, signal) { await never(signal); },
  lookupApproval: (_id, signal) => never(signal),
  resume: async () => {
    throw new ApprovalRequiredError("Approval required: again", { reason: "again", action: { id: "c", name: "t", arguments: {} }, snapshot_id: "s2" });
  },
};

test("an unauthenticated huge body is refused before the body is sent", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, agent, { host: "127.0.0.1", port: 0, authToken: "s3cret", maxBodyBytes: 1024 });
  try {
    const { port } = await server.start();
    const [status, ms] = await head(port, "POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 104857600\r\n\r\n");
    assert.match(status, /^HTTP\/1\.1 401/);
    assert.ok(ms < 2000, `401 after ${ms} ms`);
    assert.match((await head(port, "POST /run HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 104857600\r\n\r\n"))[0],
      /^HTTP\/1\.1 413/);
    assert.match((await head(port, "POST /elsewhere HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 10\r\n\r\n"))[0],
      /^HTTP\/1\.1 404/);
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("the deadline, the keepalive and a resume needing approval come from Rust", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, agent, { host: "127.0.0.1", port: 0, requestTimeoutSeconds: 0.3, keepaliveSeconds: 0.2 });
  try {
    const { port } = await server.start();
    const base = `http://127.0.0.1:${port}`;
    const lookup = await fetch(`${base}/v1/approvals/s1`);
    assert.deepEqual(await lookup.json(), { error: "context deadline exceeded" });
    const resume = await fetch(`${base}/resume/s1`, { method: "POST", body: "{}" });
    assert.equal(resume.status, 202);
    assert.equal((await resume.json()).snapshot_id, "s2");
    const events = await fetch(`${base}/events`, { signal: AbortSignal.timeout(3000) });
    const reader = events.body.getReader();
    const { value } = await reader.read();
    assert.match(new TextDecoder().decode(value), /^: keepalive\n/);
    await reader.cancel();
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("without events GET /events is an empty stream and without lookupApproval the lookup is 501, as in every SDK", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, { run: async () => "x" }, { host: "127.0.0.1", port: 0 });
  try {
    const { port } = await server.start();
    const base = `http://127.0.0.1:${port}`;
    const events = await fetch(`${base}/events?topic=t`, { signal: AbortSignal.timeout(3000) });
    assert.equal(events.status, 200);
    assert.equal(events.headers.get("content-type"), "text/event-stream");
    assert.equal(await events.text(), "");
    const lookup = await fetch(`${base}/v1/approvals/s1`);
    assert.equal(lookup.status, 501);
    assert.deepEqual(await lookup.json(), { error: "Approval lookup is not configured" });
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("Agent.streamSse yields Rust's StreamEvent SSE frames", async () => {
  const frames = [];
  for await (const frame of new Agent(new IshClient(), { model_provider: hostModel({ async generate() { return { content: "done" }; } }) }).streamSseAsync("hi")) {
    frames.push(frame);
  }
  assert.ok(frames.length > 0);
  for (const frame of frames) {
    const [name, data] = frame.split("\n");
    assert.match(name, /^event: \w+$/);
    const payload = JSON.parse(data.slice("data: ".length));
    assert.equal(`event: ${payload.event}`, name);
    assert.ok("data" in payload);
  }
});

test("HttpServerPolicy exposes the bind check and the response, stream and webhook plans", async () => {
  const { HttpServerPolicy } = await import("../dist/index.js");
  const ish = new IshClient();
  try {
    const policy = new HttpServerPolicy(ish);
    const bind = policy.validateBind({ port: 0, handlerTimeoutMs: 250 });
    assert.equal(bind.allowed, true);
    assert.equal(bind.port, 0);
    assert.equal(bind.handler_timeout_ms, 250);
    assert.equal(policy.responsePlan({ outcome: "health" }).status, 200);
    assert.equal(policy.streamPlan({ format: "sse" }).content_type, "text/event-stream");
    assert.throws(() => policy.notifyWebhook({ url: "http://127.0.0.1:9/hook", snapshotId: "s", reason: "r", action: {} }));
  } finally {
    ish.close();
  }
});

/** Send raw bytes and read until the server closes the connection. */
function exchange(port, raw) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    const socket = connect(port, "127.0.0.1", () => socket.write(raw));
    socket.setTimeout(5000, () => { socket.destroy(); reject(new Error("no close")); });
    socket.on("data", (chunk) => chunks.push(chunk)).on("error", reject)
      .on("close", () => resolve(Buffer.concat(chunks).toString("utf8")));
  });
}

const post = (body, auth = "Bearer secret") =>
  `POST /run HTTP/1.1\r\nHost: x\r\n${auth ? `Authorization: ${auth}\r\n` : ""}Content-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`;

test("run, auth, body limit, approvals, an SSE producer error and events without a handler over the Rust socket", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, {
    run: async (prompt) => {
      if (prompt === "snapshot") throw new ApprovalRequiredError("Approval required: review", { reason: "review", action: { id: "c", name: "t", arguments: {} }, snapshot_id: "s1" });
      if (prompt === "nosnapshot") return { approval_required: { reason: "review", action: { tool: "t" } } };
      return { echo: prompt };
    },
    async *stream() { yield { n: 1 }; throw new Error("producer failed"); },
  }, { port: 0, authToken: "secret", maxBodyBytes: 64 });
  try {
    const { port, listening } = server.start();
    assert.equal(listening, true);
    assert.equal(server.address().port, port);
    assert.match(await exchange(port, post('{"prompt":"hi"}')), /^HTTP\/1\.1 200 OK\r\n[\s\S]*\r\n\r\n\{"echo":"hi"\}$/);
    assert.match(await exchange(port, post('{"prompt":"hi"}', "")), /^HTTP\/1\.1 401 /);
    assert.match(await exchange(port, post(`{"prompt":"${"x".repeat(80)}"}`)), /^HTTP\/1\.1 413 /);
    const approval = await exchange(port, post('{"prompt":"snapshot"}'));
    assert.match(approval, /^HTTP\/1\.1 202 /);
    assert.equal(JSON.parse(approval.split("\r\n\r\n")[1]).snapshot_id, "s1");
    assert.match(await exchange(port, post('{"prompt":"nosnapshot"}')),
      /^HTTP\/1\.1 500 [\s\S]*\{"error":"approval request is missing snapshot_id"\}$/);
    assert.equal((await exchange(port, "GET /stream?prompt=p HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret\r\n\r\n"))
      .split("\r\n\r\n")[1], 'data: {"n":1}\n\nevent: error\ndata: {"error":"producer failed"}\n\n');
    assert.equal(await exchange(port, "GET /events?topic=t HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer secret\r\n\r\n"),
      "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n");
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("a client that leaves cancels its handler; Rust's defaults; stop is idempotent", async () => {
  const ish = new IshClient();
  const defaults = new AgentHttpServer(ish, { run: async () => null });
  assert.equal(defaults.settings.host, "127.0.0.1");
  assert.equal(defaults.settings.port, 8000);
  assert.equal(defaults.address().listening, false);
  await defaults.stopAsync();
  let cancelled;
  const aborted = new Promise((resolve) => { cancelled = resolve; });
  const server = new AgentHttpServer(ish, {
    run: (_prompt, signal) => { signal.addEventListener("abort", () => cancelled(true), { once: true }); return never(signal); },
  }, { port: 0 });
  try {
    const { port } = server.start();
    const socket = connect(port, "127.0.0.1", () => socket.write(post('{"prompt":"slow"}', "")));
    socket.on("error", () => undefined);
    await new Promise((resolve) => setTimeout(resolve, 200));
    socket.destroy();
    assert.equal(await Promise.race([aborted, new Promise((resolve) => setTimeout(() => resolve(false), 5000))]), true);
  } finally {
    assert.deepEqual(await server.stopAsync(), { stopped: true, drained: true });
    assert.equal((await server.stopAsync()).stopped, true);
    ish.close();
  }
});

test("Rust's deadline answers a handler that ignores its signal: the SDK keeps no timer of its own", async () => {
  const ish = new IshClient();
  let aborted = false;
  const server = new AgentHttpServer(ish, { run: (_prompt, signal) => {
    signal.addEventListener("abort", () => { aborted = true; }, { once: true });
    return new Promise(() => {}); // never settles
  } }, { host: "127.0.0.1", port: 0, requestTimeoutSeconds: 0.3 });
  try {
    const { port } = await server.start();
    const started = Date.now();
    const response = await fetch(`http://127.0.0.1:${port}/run`, { method: "POST", body: '{"prompt":"p"}', signal: AbortSignal.timeout(5000) });
    assert.equal(response.status, 500);
    assert.deepEqual(await response.json(), { error: "context deadline exceeded" });
    assert.ok(Date.now() - started < 3000);
    assert.equal(aborted, true);
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("an explicit handlerTimeoutMs is Rust's 504", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, { run: (_prompt, signal) => never(signal) },
    { host: "127.0.0.1", port: 0, handlerTimeoutMs: 300 });
  try {
    const { port } = await server.start();
    const response = await fetch(`http://127.0.0.1:${port}/run`, { method: "POST", body: '{"prompt":"p"}' });
    assert.equal(response.status, 504);
  } finally {
    await server.stopAsync();
    ish.close();
  }
});

test("a synchronous adapter (plain values and Iterables) serves run, stream, events and lookup as an asynchronous one does", async () => {
  const ish = new IshClient();
  const server = new AgentHttpServer(ish, {
    run: (prompt) => ({ echo: prompt }),
    *stream(prompt) { yield { prompt }; yield { n: 2 }; },
    events: () => [{ topic: "t" }],
    lookupApproval: (snapshotId) => ({ snapshot_id: snapshotId, status: "pending" }),
  }, { host: "127.0.0.1", port: 0 });
  try {
    const { port } = await server.start();
    const base = `http://127.0.0.1:${port}`;
    const run = await fetch(`${base}/run`, { method: "POST", body: '{"prompt":"hi"}' });
    assert.deepEqual(await run.json(), { echo: "hi" });
    const stream = await fetch(`${base}/stream?prompt=p`, { signal: AbortSignal.timeout(3000) });
    assert.equal(await stream.text(), 'data: {"prompt":"p"}\n\ndata: {"n":2}\n\n');
    const events = await fetch(`${base}/events?topic=t`, { signal: AbortSignal.timeout(3000) });
    assert.match(await events.text(), /\{"topic":"t"\}/);
    const lookup = await fetch(`${base}/v1/approvals/s1`);
    assert.deepEqual(await lookup.json(), { snapshot_id: "s1", status: "pending" });
  } finally {
    await server.stopAsync();
    ish.close();
  }
});
