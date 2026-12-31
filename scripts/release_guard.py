#!/usr/bin/env python3
"""Whether a run of release-all.yml has anything to release, and whether its commit may be released (standard library and `gh`).

    release_guard.py     writes `already_released=` to $GITHUB_OUTPUT

Only the head of main is released. An automatic run ends quietly when there is nothing to release: the version of its commit is
already tagged, or a higher version is. Otherwise a commit that is no longer the head of main fails the run, saying what to do.

Environment: GH_TOKEN, REPOSITORY, EVENT_NAME, SOURCE_SHA (the commit CI and conformance tested), MAIN_SHA (the head of main).
"""

from __future__ import annotations

import base64
import json
import os
import re
import subprocess
import sys
import tomllib
from typing import Callable

VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+")

Api = Callable[..., object]


def gh_api(path: str, pages: bool = False) -> object:
    """The JSON answer of one GET, any failure stops the job. With `pages`, the list of every page of it."""
    command = ["gh", "api", *(["--paginate", "--slurp"] if pages else []), path]
    done = subprocess.run(command, capture_output=True, text=True)
    if done.returncode != 0:
        raise SystemExit(f"gh api {path} failed: {done.stderr.strip()}")
    answer = json.loads(done.stdout)
    return [item for page in answer for item in page] if pages else answer


def version_at(repository: str, ref: str, api: Api) -> str:
    content = api(f"repos/{repository}/contents/Cargo.toml?ref={ref}")["content"]
    version = tomllib.loads(base64.b64decode(content).decode())["workspace"]["package"]["version"]
    if not VERSION.fullmatch(version):
        raise SystemExit(f"The workspace version at {ref} is not an exact release version: {version}")
    return version


def number(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def state(env: dict, api: Api) -> bool:
    """True when this run releases nothing; SystemExit when there is a release it may not make."""
    repository, sha, head = env["REPOSITORY"], env["SOURCE_SHA"], env["MAIN_SHA"]
    automatic = env["EVENT_NAME"] == "workflow_run"
    version = version_at(repository, sha, api)
    # matching-refs answers with a list, empty when there is no such tag; any failure of the call stops the job.
    tags = {ref["ref"].removeprefix("refs/tags/v") for ref in api(f"repos/{repository}/git/matching-refs/tags/v", pages=True)}
    # A manual run of a tagged version goes on: it is how a release that failed part-way is finished.
    if automatic and version in tags:
        print(f"::notice::v{version} is already tagged; this push is not a release.")
        return True
    higher = sorted((tag for tag in tags if VERSION.fullmatch(tag) and number(tag) > number(version)), key=number)
    if higher:
        message = f"v{version} ({sha}) is superseded: v{higher[-1]} is already released."
        if not automatic:
            raise SystemExit(message)
        print(f"::notice::{message}")
        return True
    if sha != head:
        raise SystemExit(
            f"::error::v{version} was not released: CI and conformance passed for {sha}, but the head of main is now {head}, "
            "and only the head of main is released. When CI and conformance of the head succeed, their release run releases it. "
            "If they already have, or no new run starts, run: gh workflow run release-all.yml --ref main "
            f"-f ci_run_id=<ID of the successful CI run of {head}> -f publish=true")
    return False


def main() -> int:
    line = f"already_released={str(state(dict(os.environ), gh_api)).lower()}"
    print(line)
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as handle:
            handle.write(line + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
