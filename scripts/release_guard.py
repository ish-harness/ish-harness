#!/usr/bin/env python3
"""Which commit a run of release-all.yml releases, and whether that commit is still a release (standard library and `gh`).

    release_guard.py source     the commit: the one the triggering run tested (an automatic run), or the one the given CI run
                                tested (a manual run). It must be on main. Writes `sha=` to $GITHUB_OUTPUT.
    release_guard.py state      whether the run ends here. Writes `already_released=` to $GITHUB_OUTPUT.

Main may move on while CI and conformance of a release commit run. The commit is still released as long as main carries the
same version. It is superseded when

  * a higher version than its own is tagged (an automatic run ends with a warning; a manual run fails), or
  * an automatic run finds that main now carries another version (it ends with a warning; a manual run of the commit's CI
    run releases it).

Environment: GH_TOKEN, REPOSITORY, EVENT_NAME, HEAD_SHA (automatic run), CI_RUN_ID (manual run), SOURCE_SHA (`state`).
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import subprocess
import sys
import tomllib
from typing import Callable

VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+")
SHA = re.compile(r"[0-9a-f]{40}")

Api = Callable[[str], object]


def gh_api(path: str) -> object:
    """The JSON answer of one GET; any failure stops the job."""
    done = subprocess.run(["gh", "api", path], capture_output=True, text=True)
    if done.returncode != 0:
        raise SystemExit(f"gh api {path} failed: {done.stderr.strip()}")
    return json.loads(done.stdout)


def output(line: str) -> None:
    print(line)
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def source(env: dict, api: Api) -> str:
    repository = env["REPOSITORY"]
    if env["EVENT_NAME"] == "workflow_dispatch":
        run_id = env.get("CI_RUN_ID", "")
        if not run_id.isdigit():
            raise SystemExit("ci_run_id must be a numeric GitHub Actions run ID.")
        sha = api(f"repos/{repository}/actions/runs/{run_id}")["head_sha"]
    else:
        sha = env.get("HEAD_SHA", "")
    if not SHA.fullmatch(sha):
        raise SystemExit("The source CI run did not provide a full commit SHA.")
    # main...sha read from the commit's side: `ahead` (main has it and more) or `identical`.
    status = api(f"repos/{repository}/compare/{sha}...main")["status"]
    if status not in ("ahead", "identical"):
        raise SystemExit(f"{sha} is not on main (compare says {status}); only commits of main are released.")
    return sha


def version_at(repository: str, ref: str, api: Api) -> str:
    content = api(f"repos/{repository}/contents/Cargo.toml?ref={ref}")["content"]
    version = tomllib.loads(base64.b64decode(content).decode())["workspace"]["package"]["version"]
    if not VERSION.fullmatch(version):
        raise SystemExit(f"The workspace version at {ref} is not an exact release version: {version}")
    return version


def number(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def state(env: dict, api: Api) -> bool:
    """True when this run releases nothing."""
    repository, sha = env["REPOSITORY"], env["SOURCE_SHA"]
    automatic = env["EVENT_NAME"] == "workflow_run"
    version = version_at(repository, sha, api)
    # matching-refs answers with a list, empty when there is no such tag; any failure of the call stops the job.
    tags = {ref["ref"].removeprefix("refs/tags/v") for ref in api(f"repos/{repository}/git/matching-refs/tags/v")}
    # A manual run of a tagged version goes on: it is how a release that failed part-way is finished.
    if automatic and version in tags:
        print(f"::notice::v{version} is already tagged; this push is not a release.")
        return True
    higher = sorted((tag for tag in tags if VERSION.fullmatch(tag) and number(tag) > number(version)), key=number)
    if higher:
        message = f"v{version} ({sha}) is superseded: v{higher[-1]} is already released."
        if not automatic:
            raise SystemExit(message)
        print(f"::warning::{message}")
        return True
    if automatic:
        current = version_at(repository, "main", api)
        if current != version:
            print(f"::warning::v{version} ({sha}) was not released: main has moved on to {current}. "
                  "To release it anyway, start this workflow by hand with the ID of its CI run.")
            return True
    return False


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=("source", "state"))
    args = parser.parse_args(argv)
    env = dict(os.environ)
    if args.command == "source":
        output(f"sha={source(env, gh_api)}")
    else:
        output(f"already_released={str(state(env, gh_api)).lower()}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
