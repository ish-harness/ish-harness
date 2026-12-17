import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as ish from "../dist/index.js";
import { open } from "./support.mjs";

const description = JSON.parse(readFileSync(new URL("../../generator/describe/api.json", import.meta.url), "utf8"));
const camel = (name) => name.replace(/[._]+([a-z0-9])/g, (_, c) => c.toUpperCase());

test("every operation of the description is a blocking and an asynchronous IshClient method", () => {
  const proto = ish.IshClient.prototype;
  assert.ok(description.client_methods.length > 0);
  for (const method of description.client_methods) {
    const name = camel(method.name);
    assert.equal(typeof proto[name], "function", name);
    assert.equal(typeof proto[`${name}Async`], "function", `${name}Async`);
  }
});

test("every facade of the description is exported with close() and handleId()", () => {
  for (const name of Object.keys(description.facades)) {
    assert.equal(typeof ish[name], "function", name);
    for (const member of ["handleId", "close", "closeAsync"]) assert.equal(typeof ish[name].prototype[member], "function", `${name}.${member}`);
  }
});

test("Cancellation is exported and internal helpers are not exported from index", () => {
  assert.equal(typeof ish.Cancellation, "function");
  for (const hidden of ["fromEnvelope", "hostError", "openText", "composeInput", "composeAgent", "streamOf"]) {
    assert.equal(ish[hidden], undefined, hidden);
  }
});

test("every enum is an open string type with its known values as constants", () => {
  const enums = Object.values(description.types).filter((type) => type.kind === "enum");
  assert.ok(enums.length > 50);
  for (const type of enums) {
    assert.equal(typeof ish[type.name], "object", type.name);
    for (const value of type.values) assert.ok(Object.values(ish[type.name]).includes(value.value), `${type.name}.${value.value}`);
  }
});

test("every error class of the catalogue is exported", () => {
  for (const name of Object.keys(description.errors.classes)) assert.equal(typeof ish[`${name}Error`], "function", name);
});

test("a real call through each facade creator answers a handle (smoke)", () => {
  const client = open();
  for (const name of ["ContextStore", "Scratchpad", "Plan"]) {
    const facade = ish[name].create(client, {});
    assert.equal(typeof facade.handleId(), "string");
    facade.close();
  }
  client.close();
});
