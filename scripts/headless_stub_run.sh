#!/bin/sh
# One headless `ish code run` against the scripted stub model, for the "Headless ish run against the stub model" CI job.
#
#   sh scripts/headless_stub_run.sh <ish binary> <stub base url> <output dir>
#
# Needs only a POSIX shell and the binary (it runs unchanged in a clean debian or alpine container). It writes the run's
# standard output to <output dir>/stdout.json, its standard error to <output dir>/stderr.txt (and then to this script's
# standard error), its exit code to <output dir>/exit-code and its log dir (result.json, trajectory.json, ish-code.log) to
# <output dir>/logs; scripts/check_headless_run.py then checks them (and that the key appears in none of them). The task is read
# from standard input, the key is a fixed fake, and nothing is read from $HOME.
set -u
ish="$1"
base_url="$2"
out="$3"
mkdir -p "$out/logs" "$out/workspace" "$out/config"
STUB_KEY=stub-key
export STUB_KEY
echo "Run the command, then report." | "$ish" code run --task-file - --workspace "$out/workspace" --model stub-model \
  --base-url "$base_url" --api-key-env STUB_KEY --provider-api chat-completions --output-format json \
  --config-dir "$out/config" --log-dir "$out/logs" --trajectory "$out/logs/trajectory.json" --mode auto \
  > "$out/stdout.json" 2> "$out/stderr.txt"
code=$?
cat "$out/stderr.txt" >&2
echo "$code" > "$out/exit-code"
exit 0
