#!/usr/bin/env python3
"""What the registries hold of a release, compared byte for byte with the files this release run prepared.

    verify_release_registries.py preflight --manifest M --prepared DIR --source-sha SHA
    verify_release_registries.py check REGISTRY --manifest M --prepared DIR --source-sha SHA [--stage DIR]
    verify_release_registries.py wait --manifest M --prepared DIR --source-sha SHA [--timeout-minutes 60]

`preflight` runs before any publish job and asks every registry. It fails when one of them holds this version from another build
or commit, or does not answer: one immutable version must never come from two commits, so such a version is left as it is and the
next one is released. It passes when the registries hold nothing, or parts of exactly this build (a re-run finishes those). The Go
module tags are generated only in their publish job, so here an existing tag must sit on this commit and its platform module must
hold this build's library.

A version that is already on a registry is never trusted by its name: each publish job runs `check` for its registry first. A
version the registry serves with the same bytes (or, for crates, from the same commit) is skipped; one it serves with other bytes
fails the job, naming what differs, because a release must not mix two builds under one version (bump the version instead). What
the registry lacks is published: `check` writes `publish_needed=true|false` to $GITHUB_OUTPUT, and for PyPI copies the missing
files to --stage.

What is compared, per registry:
  crates.io      every publishable workspace crate: the commit in the published .crate's .cargo_vcs_info.json (cargo writes it)
  PyPI           every file: its sha256 (PyPI's digests); a file PyPI has that this release did not build is a difference too
  npm            the tarball's sha512 (the registry's dist.integrity)
  NuGet          every entry of the package except .signature.p7s (nuget.org adds its repository signature to the uploaded file)
  Maven Central  the sha1 of the jar, sources jar, javadoc jar and POM (the .sha1 files Central serves)

`wait` runs after every publish job succeeded and before the version tag and the GitHub release: it polls until every registry
serves every file with the prepared bytes and every Go module tag holds the module generated from the approved source (its commit's
parent is that source and its module tree is the one the tag job generated), and fails at once on a difference. Registries index a new version with a delay (Maven Central's mirror can take tens of minutes); a timeout
fails the job and a re-run checks again.
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import hashlib
import http.client
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.error
import urllib.request
import zipfile
import zlib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "sdks/conformance"))

USER_AGENT = "ish-harness-release-check/1.0 (https://github.com/ish-harness/ish-harness)"
GO_MODULES = ("sdks/go", "sdks/go/native/darwin-arm64", "sdks/go/native/linux-amd64", "sdks/go/native/linux-arm64",
              "sdks/go/native/windows-amd64")
MAVEN_PATH = "https://repo1.maven.org/maven2/io/github/ish-harness/ish-harness"

Fetch = Callable[[str], tuple[int, bytes]]


@dataclass
class State:
    """What a registry lacks (to publish) and how what it has differs from this release (a failure)."""
    missing: list[str] = field(default_factory=list)
    different: list[str] = field(default_factory=list)


def fetch(url: str) -> tuple[int, bytes]:
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=60) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, b""
    # No answer, or half of one (a timeout, a reset connection, a body cut short): the same to a caller.
    except (OSError, http.client.HTTPException):
        return 0, b""


def answered(status: int, what: str) -> bool:
    """True for 200, False for 404; any other answer is an error (an outage must not read as "not published")."""
    if status not in (200, 404):
        raise RuntimeError(f"{what}: unexpected answer HTTP {status}")
    return status == 200


@contextlib.contextmanager
def reading(what: str):
    """Around the reading of a 200 answer: one that cannot be read (empty, cut short, or another kind of file) is an
    error like an outage, so it is waited for and fails a preflight."""
    try:
        yield
    except (ValueError, LookupError, AttributeError, TypeError, EOFError, OSError, tarfile.TarError, zipfile.BadZipFile,
            zlib.error) as error:
        raise RuntimeError(f"{what}: unreadable answer ({type(error).__name__}: {error})") from error


def sha(data: bytes, algorithm: str = "sha256") -> str:
    return hashlib.new(algorithm, data).hexdigest()


def pypi(manifest: dict, prepared: Path, get: Fetch, _source_sha: str) -> State:
    status, body = get(f"https://pypi.org/pypi/ish-harness/{manifest['version']}/json")
    published = {}
    if answered(status, "PyPI"):
        with reading("PyPI"):
            published = {item["filename"]: item["digests"]["sha256"] for item in json.loads(body).get("urls", [])}
    state = State(missing=sorted(set(manifest["pypi"]) - set(published)))
    for name, digest in sorted(published.items()):
        if name not in manifest["pypi"]:
            state.different.append(f"PyPI has {name}, which this release did not build")
        elif sha((prepared / "pypi" / name).read_bytes()) != digest:
            state.different.append(f"PyPI's {name} is not the file this release built (sha256 {digest})")
    return state


def npm(manifest: dict, prepared: Path, get: Fetch, _source_sha: str) -> State:
    name = manifest["npm"][0]
    status, body = get(f"https://registry.npmjs.org/ish-harness/{manifest['version']}")
    if not answered(status, "npm"):
        return State(missing=[name])
    with reading("npm"):
        integrity = json.loads(body).get("dist", {}).get("integrity", "")
    ours = "sha512-" + base64.b64encode(hashlib.sha512((prepared / "npm" / name).read_bytes()).digest()).decode()
    return State(different=[] if integrity == ours else [f"npm's ish-harness@{manifest['version']} is not {name} ({integrity})"])


def nupkg_entries(data: bytes) -> dict[str, str]:
    """The sha256 of every entry of a NuGet package except the repository signature nuget.org adds."""
    with zipfile.ZipFile(io.BytesIO(data)) as package:
        return {entry: sha(package.read(entry)) for entry in package.namelist() if entry != ".signature.p7s"}


def nuget(manifest: dict, prepared: Path, get: Fetch, _source_sha: str) -> State:
    name = manifest["nuget"][0]
    version = manifest["version"].lower()
    status, body = get(f"https://api.nuget.org/v3-flatcontainer/ish.harness/{version}/ish.harness.{version}.nupkg")
    if not answered(status, "NuGet"):
        return State(missing=[name])
    ours = nupkg_entries((prepared / "nuget" / name).read_bytes())
    with reading("NuGet"):
        theirs = nupkg_entries(body)
    differ = sorted(entry for entry in set(ours) | set(theirs) if ours.get(entry) != theirs.get(entry))
    return State(different=[f"NuGet's {name} differs from this release in {differ}"] if differ else [])


def maven(manifest: dict, prepared: Path, get: Fetch, _source_sha: str) -> State:
    version = manifest["version"]
    state = State()
    for name in sorted(manifest["maven"]):
        status, body = get(f"{MAVEN_PATH}/{version}/{name}.sha1")
        if not answered(status, f"Maven Central {name}.sha1"):
            state.missing.append(name)
            continue
        with reading(f"Maven Central {name}.sha1"):
            digest = body.decode().split()[0]
            if len(bytes.fromhex(digest)) != hashlib.sha1().digest_size:
                raise ValueError("not a SHA-1")
        if digest != sha((prepared / "java" / name).read_bytes(), "sha1"):
            state.different.append(f"Maven Central's {name} is not the file this release built")
    return state


def crate_commit(data: bytes, name: str, version: str) -> str:
    """The commit cargo recorded in a .crate (.cargo_vcs_info.json), or "" when it recorded none."""
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        try:
            member = archive.extractfile(f"{name}-{version}/.cargo_vcs_info.json")
        except KeyError:
            return ""
        return json.load(member).get("git", {}).get("sha1", "") if member else ""


def crates(manifest: dict, _prepared: Path, get: Fetch, source_sha: str, names: list[str] | None = None) -> State:
    if names is None:
        from publish_crates import workspace_packages

        names = sorted(workspace_packages()[0])
    version = manifest["version"]
    state = State()
    for name in names:
        if not answered(get(f"https://crates.io/api/v1/crates/{name}/{version}")[0], f"crates.io {name}"):
            state.missing.append(name)
            continue
        status, body = get(f"https://static.crates.io/crates/{name}/{name}-{version}.crate")
        # The API can know of a version before the file is served, right after publishing: still to wait for.
        if not answered(status, f"crates.io {name}.crate"):
            state.missing.append(name)
            continue
        with reading(f"crates.io {name}.crate"):
            commit = crate_commit(body, name, version)
        if commit != source_sha:
            state.different.append(f"crates.io's {name} {version} was published from {commit or 'an unknown commit'}, not {source_sha}")
    return state


def git(*arguments: str) -> str:
    done = subprocess.run(["git", *arguments], cwd=ROOT, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"git {arguments[0]}: {done.stderr.strip()}")
    return done.stdout


def go_trees(commit: str) -> dict[str, str]:
    """The tree of every Go module directory in `commit`."""
    return {module: git("rev-parse", f"{commit}:{module}").strip() for module in GO_MODULES}


def released_modules(version: str, source_sha: str, state: State) -> list[tuple[str, str, str]]:
    """(tag ref, module, commit) of every Go module tag origin has, the absent ones noted in `state.missing`; a tag on a commit
    whose only parent is not the source is noted in `state.different`."""
    found = []
    listed = git("ls-remote", "origin", *(f"refs/tags/{module}/v{version}" for module in GO_MODULES))
    refs = {line.split("\t")[1] for line in listed.splitlines() if "\t" in line}
    for module in GO_MODULES:
        ref = f"refs/tags/{module}/v{version}"
        if ref not in refs:
            state.missing.append(ref)
            continue
        git("fetch", "--quiet", "--no-tags", "origin", ref)
        commit = git("rev-parse", "FETCH_HEAD^{commit}").strip()
        # The parents as the commit object records them: a shallow clone would hide them from rev-parse.
        header = git("cat-file", "commit", commit).split("\n\n")[0].splitlines()
        parents = [line.split()[1] for line in header if line.startswith("parent ")]
        if parents != [source_sha]:
            state.different.append(f"{ref} is on {commit}, whose parent is {parents}, not the approved source {source_sha}")
        found.append((ref, module, commit))
    return found


def go_tags(manifest: dict, _prepared: Path, _get: Fetch, source_sha: str) -> State:
    """Every module tag must exist, sit on a commit whose only parent is the approved source, and hold the module tree the tag
    job generated from it (manifest["go_trees"])."""
    expected = manifest["go_trees"]
    state = State()
    for ref, module, commit in released_modules(manifest["version"], source_sha, state):
        tree = git("rev-parse", f"{commit}:{module}").strip()
        if tree != expected.get(module):
            state.different.append(f"{ref} holds the module tree {tree}, not the generated {expected.get(module)}")
    return state


def go_sources(manifest: dict, prepared: Path, _get: Fetch, source_sha: str) -> State:
    """What can be said of the Go module tags before the tag job generates their modules: a tag that exists sits on the source,
    and a platform module holds the library this run prepared for it."""
    state = State()
    for ref, module, commit in released_modules(manifest["version"], source_sha, state):
        platform = module.removeprefix("sdks/go/native/")
        for name in manifest["go_native"]:
            if not name.startswith(f"{platform}/"):
                continue
            ours = git("hash-object", "--no-filters", str(prepared.resolve() / "go-native" / name)).strip()
            listed = git("ls-tree", commit, "--", f"sdks/go/native/{name}").split()
            if listed[2:3] != [ours]:
                state.different.append(f"{ref} does not hold the library this release built ({name})")
    return state


CHECKS = {"crates": crates, "pypi": pypi, "nuget": nuget, "maven": maven, "npm": npm, "go": go_tags}
PREFLIGHT = {**CHECKS, "go": go_sources}


def states(manifest: dict, prepared: Path, get: Fetch, source_sha: str, checks: dict) -> dict[str, State]:
    """Every registry's state; one that does not answer (an outage) is still waited for."""
    found = {}
    for name, check in checks.items():
        try:
            found[name] = check(manifest, prepared, get, source_sha)
        except RuntimeError as error:
            found[name] = State(missing=[str(error)])
    return found


def preflight(manifest: dict, prepared: Path, get: Fetch, source_sha: str, checks: dict = PREFLIGHT) -> int:
    """1 when any registry holds this version from another build or commit, or cannot be asked; all of them are asked."""
    version = manifest["version"]
    other, unanswered = False, False
    for name, check in checks.items():
        try:
            state = check(manifest, prepared, get, source_sha)
        except RuntimeError as error:
            unanswered = True
            print(f"{name}: cannot be asked: {error}", file=sys.stderr)
            continue
        other = other or bool(state.different)
        for problem in state.different:
            print(f"{name}: {problem}", file=sys.stderr)
        if not state.different:
            print(f"{name}: lacks {state.missing}; what it has of {version} is this release's", flush=True)
    if other:
        print(f"{version} is already published, in part, from another build or commit. Nothing is uploaded: release the next version.",
              file=sys.stderr)
    elif unanswered:
        print("Nothing is uploaded while a registry cannot be asked: re-run the failed jobs when it answers.", file=sys.stderr)
    return 1 if other or unanswered else 0


def check_one(args: argparse.Namespace, manifest: dict) -> int:
    state = CHECKS[args.registry](manifest, args.prepared, fetch, args.source_sha)
    for problem in state.different:
        print(f"{args.registry}: {problem}", file=sys.stderr)
    if state.different:
        print(f"{args.registry} already holds {manifest['version']} built from something else; release a new version.", file=sys.stderr)
        return 1
    print(f"{args.registry}: {len(state.missing)} to publish {state.missing}; everything else already there is this release's", flush=True)
    if args.stage:
        args.stage.mkdir(parents=True, exist_ok=True)
        for name in state.missing:
            shutil.copy2(args.prepared / args.registry / name, args.stage / name)
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            output.write(f"publish_needed={'true' if state.missing else 'false'}\n")
    return 0


def wait(args: argparse.Namespace, manifest: dict) -> int:
    deadline = time.monotonic() + args.timeout_minutes * 60
    checks = dict(CHECKS)
    while True:
        found = states(manifest, args.prepared, fetch, args.source_sha, checks)
        different = {name: state.different for name, state in found.items() if state.different}
        waiting = {name: state.missing for name, state in found.items() if state.missing}
        for name in checks:
            print(f"{name}: {different.get(name) or (f'waiting for {waiting[name]}' if name in waiting else 'serves this release')}", flush=True)
        if different:
            print("A registry serves other bytes than this release built; the release stops.", file=sys.stderr)
            return 1
        if not waiting:
            print(f"Every registry serves {manifest['version']} as this release built it.")
            return 0
        if time.monotonic() >= deadline:
            print(f"Timed out waiting for {', '.join(waiting)}; re-run the job to check again.", file=sys.stderr)
            return 1
        # A registry that served the release keeps serving it: only the others are asked again.
        checks = {name: check for name, check in checks.items() if name in waiting}
        time.sleep(args.interval_seconds)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    trees = commands.add_parser("go-trees", help="print the module trees of a Go release commit, as JSON")
    trees.add_argument("--commit", required=True)
    for command in ("preflight", "check", "wait"):
        sub = commands.add_parser(command)
        if command == "check":
            sub.add_argument("registry", choices=sorted(CHECKS))
            sub.add_argument("--stage", type=Path, help="PyPI: copy the files the registry lacks here")
        elif command == "wait":
            sub.add_argument("--timeout-minutes", type=float, default=60)
            sub.add_argument("--interval-seconds", type=float, default=30)
        sub.add_argument("--manifest", type=Path, required=True)
        sub.add_argument("--prepared", type=Path, required=True)
        sub.add_argument("--source-sha", required=True)
        sub.add_argument("--go-trees", type=json.loads, help="the output of `go-trees` for the generated Go release commit")
    args = parser.parse_args(argv)
    if args.command == "go-trees":
        print(json.dumps(go_trees(args.commit), separators=(",", ":")))
        return 0
    manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
    if args.command == "preflight":
        return preflight(manifest, args.prepared, fetch, args.source_sha)
    if args.command == "wait" or args.registry == "go":
        if not args.go_trees:
            parser.error("--go-trees is required to verify the Go module tags")
        manifest["go_trees"] = args.go_trees
    return check_one(args, manifest) if args.command == "check" else wait(args, manifest)


if __name__ == "__main__":
    raise SystemExit(main())
