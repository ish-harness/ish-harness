// The tests have a user's folder of their own (loaded with `--import` before them): without a store given, a session goes to
// `<the user's data folder>/ish/sessions.db`, which is never the one of whoever runs the tests.
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// The test files run in processes of their own, which get the folder of the first.
if (process.env.ISH_TEST_HOME === undefined) {
  const home = mkdtempSync(join(tmpdir(), "ish-test-home-"));
  // the variables the core finds the data folder with (macOS, Windows, Linux), and the one a user may name another with
  for (const name of ["ISH_TEST_HOME", "HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR"]) process.env[name] = home;
  process.on("exit", () => rmSync(home, { recursive: true, force: true }));
}
