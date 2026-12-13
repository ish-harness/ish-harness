import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import test from "node:test";

const packageDirectory = fileURLToPath(new URL("..", import.meta.url));

test("public declarations match the Rust wire payload and supported options", () => {
  const compiler = fileURLToPath(
    new URL("../node_modules/typescript/bin/tsc", import.meta.url),
  );
  const result = spawnSync(
    process.execPath,
    [
      compiler,
      "--strict",
      "--noEmit",
      "--skipLibCheck",
      "--target",
      "ES2022",
      "--module",
      "NodeNext",
      "--moduleResolution",
      "NodeNext",
      "--exactOptionalPropertyTypes",
      "test/types/stream-event.ts",
      "test/types/host-subagent.ts",
      "test/types/model-config.ts",
      "test/types/named-types.ts",
    ],
    { cwd: packageDirectory, encoding: "utf8" },
  );

  assert.equal(result.status, 0, `${result.stdout}${result.stderr}`);
});

test("the operation registries and string enums exist at run time", async () => {
  const { CryptoSha256RequestForcedBackend, RequestTypes, ResponseTypes } = await import("../dist/index.js");
  assert.equal(CryptoSha256RequestForcedBackend.Aarch64Crypto, "aarch64-crypto");
  assert.equal(RequestTypes["events.poll"], "EventsPollRequest");
  assert.equal(ResponseTypes["events.poll"], "EventsPollResponse");
  assert.equal(ResponseTypes["context.compact_messages"], "JsonValue"); // not a JSON object: no named type
  assert.equal(RequestTypes["statistics.percentiles"], undefined); // rust_internal: types only, no registry entry
});
