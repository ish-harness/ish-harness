// The answer of an open call stays raw in the handle cell: a member is decoded when it is read.
import assert from "node:assert/strict";
import { test } from "node:test";
import { HandleCell } from "../dist/runtime.js";

test("a bad member of an open answer is decode_failed when it is read, and the object closes", () => {
  const cell = HandleCell.of("Fleet", "cycle_detector_unknown", "handle", { warnings: 5 });
  assert.throws(() => cell.member("member", "warnings", ["l", ["s", "Warning"]]), (error) => error.code === "decode_failed");
  cell.close();
});
