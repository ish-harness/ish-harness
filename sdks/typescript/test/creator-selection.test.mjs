import test from "node:test";
import * as ish from "../dist/index.js";

test("storage creator ignores the file path", () => {
  new ish.Persistence({ path: "missing-directory/ignored.db", capacity: 8, storage: () => null }).close();
});
