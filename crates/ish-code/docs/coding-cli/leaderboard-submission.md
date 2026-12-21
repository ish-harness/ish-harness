---
id: leaderboard-submission
title: Submitting ish code to a leaderboard
slug: /coding-cli/leaderboard-submission
---

# Submitting `ish code` to a leaderboard

`ish code` is built to be submitted to any coding-agent leaderboard: a static binary, a headless command, configuration
by flags and `ISH_*` variables, logs in files, an ATIF trajectory, and a machine-readable description of its
settings. Nothing in the release is tied to one board. The steps below are done at submission time, once per board
and version. Adding a board needs no code change.

1. **Read the board's current rules.** Rules, validators and file formats change between board versions; read the
   ones in force on the day of the submission, not an earlier copy.
2. **Pick the release.** Use an exact, non-prerelease version from the GitHub release (the tarball for the runner's
   architecture and its sha256). The version is recorded in the settings record.
3. **Generate the settings record** with the setup you will submit:

   ```sh
   ish code settings --format json --model <model> --provider-api <wire> --effort <effort> \
     --context-window <n> --max-output-tokens <n> --isolated > settings.json
   ```

   Every entry carries a `file:line` reference into the release's source tree, which the board's form can quote.
4. **Write the board's manifest or form from the record**, not from memory. Run command: `ish code run --task-file
   <task> --workspace <dir> --isolated --model ... --trajectory <path> --log-dir <dir>` with the board's own
   placeholders for the model, base URL and key variable (`--base-url`, `--api-key-env`).
   For the Harness Leaderboard that is `community/<id>/manifest.json` with `wire_api` set to
   `openai-chat-reasoning-content`.
5. **Run the board's own validator** on what you wrote.
6. **Dry run.** Start the run command with the board's placeholder values and check that they reach the request bytes
   unchanged (model id, base URL, the key read from the named variable, effort, limits).
7. **Run the leak scan** with the board's task list over the release tarball and the default prompt and tool text:

   ```sh
   scripts/leak_scan.py <task-list> --tarball ish-<version>-<target>.tar.gz --ish ./ish
   ```

   A match means task names, task text or answers are present in what you would ship: stop and report it.
8. **Record** the board, the date, the `ish` version and the sha256 of the tarball with the submission.
