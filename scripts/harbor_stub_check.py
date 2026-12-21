#!/usr/bin/env python3
"""Run `ish code run` through Harbor against the stub model and check Harbor reads the ATIF trajectory.

    python3 scripts/harbor_stub_check.py --tarball-dir dist/release --base-url http://172.17.0.1:8089/v1

Needs `harbor` (the version pinned in ci.yml) and Docker. The script
  1. finds ish-<version>-x86_64-unknown-linux-musl.tar.gz in --tarball-dir and checks its .sha256 file,
  2. writes a one-task Harbor dataset and a small Harbor agent that installs that tarball in the task
     container and runs `ish code run --isolated` against --base-url (the stub model),
  3. runs the job, then requires: the trial finished without an exception, Harbor's own ATIF model parses
     <trial>/agent/trajectory.json, the trajectory has at least one agent step, and the answer text
     (--expect, default "stub answer") appears in it.
Exit status 0 only when all of that holds. No credentials are used: the key is a fixed dummy value.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

TARBALL_RE = re.compile(r"^ish-(\d+\.\d+\.\d+)-x86_64-unknown-linux-musl\.tar\.gz$")
MODEL = "stub-model"
DUMMY_KEY = "stub-key"
TASK_NAME = "local/ish-stub"
INSTRUCTION = "Reply with the word done.\n"

DOCKERFILE = """FROM ubuntu:24.04
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends ca-certificates tar && rm -rf /var/lib/apt/lists/*
WORKDIR /app
"""

TASK_TOML = """schema_version = "1.4"
artifacts = []

[task]
name = "%s"
version = "1.0.0"
description = "Install check for ish code with a stub model."
authors = []
keywords = []

[metadata]

[verifier]
timeout_sec = 120.0

[agent]
timeout_sec = 300.0

[environment]
build_timeout_sec = 600.0
""" % TASK_NAME

TEST_SH = """#!/bin/bash
mkdir -p /logs/verifier
echo 1 > /logs/verifier/reward.txt
"""

# The Harbor agent, written next to the task and imported by `harbor run --agent-import-path`.
AGENT_PY = '''\
import json
import pathlib
import shlex

from harbor.agents.installed.base import BaseInstalledAgent
from harbor.models.agent.context import AgentContext
from harbor.models.trajectories import Trajectory


class IshStubAgent(BaseInstalledAgent):
    """Installs the ish release tarball in the task container and runs `ish code run`."""

    @staticmethod
    def name() -> str:
        return "ish"

    def get_version_command(self):
        return "ish --version"

    def parse_version(self, stdout: str) -> str:
        return stdout.strip().split()[-1]

    async def install(self, environment):
        tarball = pathlib.Path(self._extra_env_value("CHECK_TARBALL"))
        await environment.upload_file(tarball, "/tmp/" + tarball.name)
        await self.exec_as_root(
            environment,
            command="tar -xzf /tmp/%s -C /tmp && install -m 0755 /tmp/%s/ish /usr/local/bin/ish && ish --version"
            % (shlex.quote(tarball.name), shlex.quote(tarball.name[: -len(".tar.gz")])),
        )

    def _extra_env_value(self, key):
        return self._extra_env[key]

    def populate_context_post_run(self, context: AgentContext) -> None:
        path = self.logs_dir / "trajectory.json"
        if not path.exists():
            return
        trajectory = Trajectory.model_validate_json(path.read_text())
        metrics = trajectory.final_metrics
        if metrics is not None:
            context.n_input_tokens = metrics.total_prompt_tokens
            context.n_output_tokens = metrics.total_completion_tokens

    async def run(self, instruction, environment, context):
        env = self._extra_env
        command = (
            "mkdir -p /logs/agent && printf %s "
            + shlex.quote(instruction)
            + " | ish code run --task-file - --workspace /app --model "
            + shlex.quote(env["CHECK_MODEL"])
            + " --base-url "
            + shlex.quote(env["CHECK_BASE_URL"])
            + " --api-key-env STUB_KEY --provider-api chat-completions --output-format json"
            + " --config-dir /tmp/ish-config --isolated > /logs/agent/stdout.json"
        )
        await self.exec_as_agent(environment, command=command, env={"STUB_KEY": env["STUB_KEY"]})
'''


def sha256_of(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def find_tarball(directory):
    """The single x86_64 musl release tarball in `directory`, its sha256 file checked."""
    found = sorted(p for p in pathlib.Path(directory).glob("ish-*-x86_64-unknown-linux-musl.tar.gz") if TARBALL_RE.match(p.name))
    if len(found) != 1:
        raise SystemExit("expected exactly one ish-<version>-x86_64-unknown-linux-musl.tar.gz in %s, found %d" % (directory, len(found)))
    tarball = found[0]
    sha_file = tarball.with_name(tarball.name + ".sha256")
    if not sha_file.is_file():
        raise SystemExit("missing %s" % sha_file.name)
    recorded = sha_file.read_text().split()
    if not recorded or recorded[0] != sha256_of(tarball):
        raise SystemExit("sha256 mismatch for %s" % tarball.name)
    return tarball


def write_task(root):
    """Write the one-task dataset under `root`; returns the task directory."""
    task = pathlib.Path(root) / "ish-stub"
    (task / "environment").mkdir(parents=True)
    (task / "tests").mkdir()
    (task / "instruction.md").write_text(INSTRUCTION)
    (task / "task.toml").write_text(TASK_TOML)
    (task / "environment" / "Dockerfile").write_text(DOCKERFILE)
    test = task / "tests" / "test.sh"
    test.write_text(TEST_SH)
    test.chmod(0o755)
    return task


def write_agent(root):
    path = pathlib.Path(root) / "ish_harbor_agent.py"
    path.write_text(AGENT_PY)
    return path


def check_trajectory(doc, expect):
    """Problems (a list of strings, empty when fine) in a parsed ATIF document."""
    problems = []
    if not isinstance(doc, dict):
        return ["trajectory is not a JSON object"]
    if not str(doc.get("schema_version", "")).startswith("ATIF-"):
        problems.append("schema_version is not ATIF-*")
    steps = doc.get("steps")
    if not isinstance(steps, list) or not steps:
        return problems + ["trajectory has no steps"]
    agent_steps = [s for s in steps if isinstance(s, dict) and s.get("source") == "agent"]
    if not agent_steps:
        problems.append("trajectory has no agent step")
    if expect not in json.dumps(steps):
        problems.append("answer text %r not found in the trajectory" % expect)
    return problems


def find_trials(jobs_dir):
    return sorted(p.parent for p in pathlib.Path(jobs_dir).rglob("agent") if p.is_dir() and (p.parent / "result.json").is_file())


def check_trial(trial, expect):
    """Problems for one trial directory: exception, unreadable or incomplete trajectory."""
    problems = []
    result = json.loads((trial / "result.json").read_text())
    if result.get("exception_info"):
        problems.append("trial raised: %s" % json.dumps(result["exception_info"])[:500])
    trajectory = trial / "agent" / "trajectory.json"
    if not trajectory.is_file():
        return problems + ["agent/trajectory.json is missing"]
    text = trajectory.read_text()
    try:
        doc = json.loads(text)
    except ValueError as err:
        return problems + ["trajectory is not JSON: %s" % err]
    problems += check_trajectory(doc, expect)
    try:
        from harbor.models.trajectories import Trajectory

        Trajectory.model_validate_json(text)
    except ImportError:
        problems.append("harbor is not installed; cannot validate the trajectory")
    except Exception as err:  # Harbor's own parse is the check
        problems.append("Harbor cannot read the trajectory: %s" % str(err)[:500])
    return problems


def run_job(work, tarball, base_url, extra_args=()):
    task = write_task(work / "tasks")
    write_agent(work)
    env = dict(os.environ)
    env["PYTHONPATH"] = str(work) + os.pathsep + env.get("PYTHONPATH", "")
    cmd = [
        "harbor", "run", "--path", str(task),
        "--agent", "ish_harbor_agent:IshStubAgent",
        "--ae", "CHECK_TARBALL=%s" % tarball.resolve(),
        "--ae", "CHECK_BASE_URL=%s" % base_url,
        "--ae", "CHECK_MODEL=%s" % MODEL,
        "--ae", "STUB_KEY=%s" % DUMMY_KEY,
        "--jobs-dir", str(work / "jobs"),
        "--job-name", "ish-stub",
        "--yes", "--quiet",
        *extra_args,
    ]
    print("+ " + " ".join(cmd), flush=True)
    return subprocess.run(cmd, env=env).returncode


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--tarball-dir", required=True)
    parser.add_argument("--base-url", required=True, help="stub model base URL as the task container sees it")
    parser.add_argument("--expect", default="stub answer")
    parser.add_argument("--work-dir", help="keep the task and job output here (default: a temporary folder)")
    parser.add_argument("--harbor-arg", action="append", default=[], help="extra argument for `harbor run` (repeatable)")
    args = parser.parse_args(argv)

    tarball = find_tarball(args.tarball_dir)
    if not shutil.which("harbor"):
        raise SystemExit("harbor is not on PATH (pip install harbor==<pinned version>)")
    own = args.work_dir is None
    work = pathlib.Path(tempfile.mkdtemp(prefix="ish-harbor-") if own else args.work_dir).resolve()
    work.mkdir(parents=True, exist_ok=True)
    try:
        code = run_job(work, tarball, args.base_url, args.harbor_arg)
        if code != 0:
            print("harbor run exited with %d" % code, file=sys.stderr)
            return 1
        trials = find_trials(work / "jobs")
        if len(trials) != 1:
            print("expected one trial, found %d" % len(trials), file=sys.stderr)
            return 1
        problems = check_trial(trials[0], args.expect)
        for problem in problems:
            print("FAIL: " + problem, file=sys.stderr)
        if problems:
            return 1
        print("OK: Harbor ran %s and read %s" % (tarball.name, trials[0] / "agent" / "trajectory.json"))
        return 0
    finally:
        if own:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
