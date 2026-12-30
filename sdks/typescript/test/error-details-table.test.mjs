// The one table of typed and raw error details (sdks/generator/details_cases.json), read by every SDK.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { Agent, errors, Tool } from "../dist/index.js";
import { hostError } from "../dist/native.js";
import { openEnvelope } from "../dist/runtime.js";

const { ApprovalRequiredError, BudgetExceededError, IshError } = errors;
const LANGUAGE = "typescript";
const CASES = JSON.parse(readFileSync(new URL("../../generator/details_cases.json", import.meta.url), "utf8"));
const SPECIAL = { nan: NaN, surrogate: "\ud800" };

// The rows this language can write, with its accepted differences in place of the row's values.
const rows = (section) => CASES[section].filter((row) => (row.only ?? [LANGUAGE]).includes(LANGUAGE)).map((row) => ({ ...row, ...row.differs?.[LANGUAGE] }));
const values = (members) => members && Object.fromEntries(Object.entries(members).map(([name, value]) => [name, value?.$ ? SPECIAL[value.$] : value]));
const kept = (details) => Object.fromEntries(Object.entries(details).filter(([name]) => name !== "message" && !name.startsWith("callback_")));

function raw(error) {
  try {
    return kept(error.rawDetails);
  } catch (refused) {
    return { refused: refused.code };
  }
}

// a member the record holds as null is unset, as a record of the other languages leaves it
const typed = (error) => (error.details === undefined || error.details === null ? null : kept(Object.fromEntries(Object.entries(error.details).filter(([, value]) => value != null))));
const expectedRaw = (row) => (row.refused ? { refused: row.refused } : values(row.raw));

function compare(found, name, expected, actual) {
  try {
    assert.deepStrictEqual({ ...actual }, { ...expected });
    assert.equal(actual === null, expected === null);
  } catch {
    found.push(`${name}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

async function raisedInATool(raised, kind) {
  const fail = () => { throw raised; };
  const model = () => ({ content: "", tool_calls: [{ id: "c", name: "echo", arguments: {} }] });
  try {
    await new Agent({ model_handler: model, tools: [new Tool("echo", "Echo", { type: "object" }, fail)], tool_errors: "raise" }).run("x");
  } catch (arrived) {
    assert.ok(arrived instanceof kind, String(arrived));
    return arrived;
  }
  throw new Error("the tool's error did not arrive");
}

function withoutALibrary() {
  const found = [];
  for (const row of rows("caller")) {
    const made = new BudgetExceededError("spent", values(row.record));
    compare(found, `raw, ${row.name}`, { refused: CASES.no_library.raw_error }, raw(made));
    compare(found, `typed, ${row.name}`, row.typed && values(row.typed), typed(made));
  }
  for (const row of rows("loader")) {
    const error = hostError(row.code, row.members);
    compare(found, `loader raw, ${row.name}`, row.raw, raw(error));
    compare(found, `loader typed, ${row.name}`, row.typed, typed(error));
  }
  return found;
}

// The child process below imports this file with no library: it asks for the rows alone.
if (process.env.ISH_TABLE_CHILD) {
  console.log("FOUND" + JSON.stringify(withoutALibrary()));
} else {
  test("the details of an error from Rust follow the table", () => {
    const found = [];
    for (const row of rows("rust")) {
      try {
        openEnvelope(`{"ok":false,"error":"x","code":"budget_exceeded","details":${row.sent}}`);
        found.push(`${row.name}: no error`);
      } catch (error) {
        assert.ok(error instanceof IshError, String(error));
        if (error instanceof BudgetExceededError) {
          compare(found, `raw, ${row.name}`, values(row.raw), raw(error));
          compare(found, `typed, ${row.name}`, row.typed && values(row.typed), typed(error));
        } else {
          compare(found, `error, ${row.name}`, { code: row.error }, { code: error.code });
        }
      }
    }
    assert.deepEqual(found, []);
  });

  test("the details of an error the caller made follow the table", async () => {
    const found = [];
    for (const row of rows("caller")) {
      const record = values(row.record);
      const made = new BudgetExceededError("spent", record);
      compare(found, `raw, ${row.name}`, expectedRaw(row), raw(made));
      compare(found, `typed, ${row.name}`, row.typed && values(row.typed), typed(made));
      const arrived = await raisedInATool(new BudgetExceededError("spent", record), BudgetExceededError);
      compare(found, `raised raw, ${row.name}`, values(row.raised_raw), raw(arrived));
      compare(found, `raised typed, ${row.name}`, row.raised_typed && values(row.raised_typed), typed(arrived));
    }
    assert.deepEqual(found, []);
  });

  test("a record a tool reports follows the table", async () => {
    for (const row of rows("report")) {
      const raised = new IshError("spent", row.code, JSON.parse(row.sent));
      const arrived = await raisedInATool(raised, ApprovalRequiredError);
      // JavaScript has one number type: a whole float and its integer cannot be told apart here; the other five SDKs tell them.
      assert.deepEqual(arrived.rawDetails.spent, row.spent, row.name);
    }
  });

  test("the details with no library follow the table", () => {
    const program = `import "./error-details-table.test.mjs";`;
    const child = spawnSync(process.execPath, ["--input-type=module", "-e", program], {
      cwd: new URL(".", import.meta.url), encoding: "utf8", timeout: 120_000, env: { ...process.env, ISH_NATIVE_LIBRARY: "/nonexistent/ish", ISH_TABLE_CHILD: "1" },
    });
    assert.match(child.stdout, /^FOUND\[\]$/m, child.stdout + child.stderr);
  });
}
