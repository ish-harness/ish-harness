// Every declared member of every operation's response type, filled, is read back by its public name: a type that cannot show a member
// Rust sends is found here. The values are written by sdks/generator/targets/member_samples.py.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { decodeShape } from "../dist/runtime.js";
import { OPERATIONS } from "../dist/shapes.js";

const read = (path) => JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8"));
const types = read("../../generator/describe/api.json").types;

/** What a caller reads from `got` for the sample `want` of the type `ref`. */
function shown(got, want, ref, at, problems) {
  if (ref.k === "list") {
    if (got?.length !== want.length) problems.push(`${at}: ${got?.length} of ${want.length}`);
    else want.forEach((item, index) => shown(got[index], item, ref.of, at, problems));
  } else if (ref.k === "map") {
    for (const [key, item] of Object.entries(want)) shown(got?.[key], item, ref.of, `${at}.${key}`, problems);
  } else if (ref.k === "bytes") {
    if (Buffer.from(got ?? []).toString("base64") !== want) problems.push(`${at}: ${got}`);
  } else if (ref.k === "type" && types[ref.name].kind !== "enum") {
    const described = types[ref.name].kind === "union" ? types[types[ref.name].variants[0]] : types[ref.name];
    for (const [key, item] of Object.entries(want)) {
      const field = described.fields.find((candidate) => candidate.key === key);
      if (field.shown === false) continue; // the SDK's class holds it; no caller reads it
      if (got === null || typeof got !== "object" || !Object.keys(got).includes(key)) problems.push(`${at}.${key} cannot be read`);
      else shown(got[key], item, field.type, `${at}.${key}`, problems);
    }
  } else {
    try {
      // a number Rust calls an integer may read as a bigint
      assert.deepEqual(typeof got === "bigint" ? Number(got) : got, want);
    } catch {
      problems.push(`${at}: ${String(got)} for ${JSON.stringify(want)}`);
    }
  }
}

test("every response type shows every declared member", () => {
  const samples = read("../../conformance/member_samples/responses.json");
  assert.ok(samples.length > 400);
  const problems = [];
  for (const sample of samples) {
    try {
      const got = decodeShape(sample.value, OPERATIONS[sample.op]);
      shown(got, sample.value, { k: "type", name: sample.type }, sample.type, problems);
    } catch (error) {
      problems.push(`${sample.op}: ${error.message}`);
    }
  }
  assert.deepEqual(problems.slice(0, 60), []);
});
