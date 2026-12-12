// The host worker must start whatever the entry point is (eval, print, stdin, REPL), not only under a script file. A
// blocked main thread cannot be interrupted by a test timeout, so each scenario runs in a child process with a deadline.
import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const dist = new URL("../dist/index.js", import.meta.url).href;
const body = (load) => `const { IshClient, openStorageConnector } = ${load};
const ish = new IshClient(), records = new Map();
const store = openStorageConnector(ish, { get: (c, k) => records.get(c + "/" + k) ?? null,
  put: (c, k, r) => void records.set(c + "/" + k, r), putIf: () => true, query: () => [...records.values()], delete: () => false });
store.startTrace({ traceId: "entry-trace", agentName: "agent", inputPrompt: "hi", startTime: 1 });
const ok = store.listTraces().some((t) => t.trace_id === "entry-trace") && records.has("traces/entry-trace");
store.close(); ish.close();
console.log(ok ? "entry-ok" : "entry-bad");`;
const esm = body(`await import(${JSON.stringify(dist)})`), cjs = body(`require(${JSON.stringify(fileURLToPath(dist))})`);
const cases = {
  "--input-type=module -e": [["--input-type=module", "-e", esm]],
  "-e (CommonJS require)": [["-e", cjs]],
  "-p": [["-p", `(async () => { ${esm} })()`]],
  "--input-type=module - (stdin)": [["--input-type=module", "-"], esm],
  "- (stdin)": [["-"], `(async () => { ${esm} })()`],
  "-i (REPL)": [["-i"], `(async () => { ${esm.replaceAll("\n", " ")} })()\n`],
};
for (const [name, [args, input]] of Object.entries(cases)) {
  test(`a synchronous storage connector works from node ${name}`, () => {
    const child = spawnSync(process.execPath, args, { input: input ?? "", encoding: "utf8", timeout: 20_000 });
    assert.equal(child.signal, null, `node ${name} hung: ${child.stderr}`);
    assert.match(child.stdout, /entry-ok/, child.stderr);
  });
}
