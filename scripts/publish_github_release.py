#!/usr/bin/env python3
"""Create the version tag and the GitHub release of the tested `ish` archives, or finish or check an earlier one.

    publish_github_release.py --release DIR --prepared DIR

DIR/release is the release set (`ish/`, `signing.json`, `notes.md`, `assets.txt`), DIR/prepared the files this run prepared
from CI. Environment: GH_TOKEN, GITHUB_REPOSITORY, RELEASE_VERSION, SOURCE_SHA.

  * The tag, when it exists, must be the approved source commit.
  * No release: it is created with the twelve files.
  * A draft (an interrupted run; nobody else sees it and it has no tag): it must target the approved commit and hold no other
    file. The twelve files of this run replace whatever it holds, and it is published.
  * A published release: each archive must match its published sha256 and be the tested one. A Linux or unsigned archive is
    compared byte for byte. A signed one holds the time of its signature, so its other files are compared byte for byte and its
    binary, with the signature taken off, with the approved unsigned binary.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_ish_release as packager  # noqa: E402
import sign_ish_release as signer  # noqa: E402

# gh arguments -> (exit status, stdout, stderr)
Gh = Callable[[list[str]], tuple[int, str, str]]


def gh(arguments: list[str]) -> tuple[int, str, str]:
    done = subprocess.run(["gh", *arguments], capture_output=True, text=True)
    return done.returncode, done.stdout, done.stderr


def must(run: Gh, arguments: list[str]) -> str:
    status, out, err = run(arguments)
    if status != 0:
        raise SystemExit(f"gh {' '.join(arguments[:3])} failed: {err.strip()}")
    return out


def tag_commit(run: Gh, repository: str, tag: str) -> str:
    """The commit the tag points to, "" when there is no such tag."""
    # matching-refs answers with a list, empty when there is no such tag; any failure of the call stops the job.
    refs = json.loads(must(run, ["api", f"repos/{repository}/git/matching-refs/tags/{tag}"]))
    found = next((ref["object"] for ref in refs if ref["ref"] == f"refs/tags/{tag}"), None)
    if found is None:
        return ""
    if found["type"] == "tag":
        found = json.loads(must(run, ["api", f"repos/{repository}/git/tags/{found['sha']}"]))["object"]
    return found["sha"]


def check_published(run: Gh, repository: str, tag: str, release: Path, prepared: Path, assets: list[dict]) -> None:
    ours = sorted(path.name for path in (release / "ish").iterdir())
    theirs = sorted(asset["name"] for asset in assets)
    if theirs != ours:
        raise SystemExit(f"{tag} holds {theirs}, expected {ours}")
    signed = {status["target"] for status in json.loads((release / "signing.json").read_text()) if status["signed"]}
    with tempfile.TemporaryDirectory() as scratch:
        existing = Path(scratch)
        must(run, ["release", "download", tag, "--repo", repository, "--dir", scratch, "--clobber"])
        for name in ours:
            if name.endswith(".sha256"):
                continue
            digest = f"{packager.sha256_of(existing / name)}  {name}\n".encode()
            if (existing / f"{name}.sha256").read_bytes() != digest:
                raise SystemExit(f"{tag}: the published {name} does not match its published sha256")
            if packager.parse_name(name)[1] in signed:
                problems = signer.same_release(existing / name, prepared / "ish" / name)
                if problems:
                    raise SystemExit(f"{tag}: " + "; ".join(problems))
            elif (existing / name).read_bytes() != (release / "ish" / name).read_bytes():
                raise SystemExit(f"{tag}: the published {name} is not the tested archive")
    print(f"Release {tag} already carries the tested artifacts.")


def publish(env: dict, release: Path, prepared: Path, run: Gh) -> None:
    repository, version, source = env["GITHUB_REPOSITORY"], env["RELEASE_VERSION"], env["SOURCE_SHA"]
    tag = f"v{version}"
    tagged = tag_commit(run, repository, tag)
    if tagged and tagged != source:
        raise SystemExit(f"{tag} points to {tagged}, not the approved source {source}.")
    # One `name` or `name#label` a line: the label is what the release page shows, and says "not signed" where that is so.
    assets = (release / "assets.txt").read_text(encoding="utf-8").splitlines()
    if len(assets) != 12:
        raise SystemExit(f"Expected twelve release files, assets.txt lists {len(assets)}: {assets}")
    files = [f"{release / 'ish'}/{asset}" for asset in assets]

    status, out, err = run(["release", "view", tag, "--repo", repository, "--json", "isDraft,targetCommitish,assets"])
    if status != 0:
        if "release not found" not in err:
            raise SystemExit(f"gh release view {tag} failed: {err.strip()}")
        # --target creates the tag at the approved commit when it does not exist yet.
        must(run, ["release", "create", tag, *files, "--notes-file", str(release / "notes.md"), "--repo", repository,
                   "--target", source, "--title", f"ish {version}", "--generate-notes", "--latest"])
        return
    found = json.loads(out)
    if not found["isDraft"]:
        if not tagged:
            raise SystemExit(f"{tag} is a published release without its tag")
        check_published(run, repository, tag, release, prepared, found["assets"])
        return
    if found["targetCommitish"] != source:
        raise SystemExit(f"The draft of {tag} targets {found['targetCommitish']}, not the approved source {source}.")
    others = sorted({asset["name"] for asset in found["assets"]} - {asset.partition("#")[0] for asset in assets})
    if others:
        raise SystemExit(f"The draft of {tag} holds files this release did not make: {others}")
    must(run, ["release", "upload", tag, *files, "--repo", repository, "--clobber"])
    generated = json.loads(must(run, ["api", "--method", "POST", f"repos/{repository}/releases/generate-notes",
                                      "-f", f"tag_name={tag}", "-f", f"target_commitish={source}"]))["body"]
    with tempfile.TemporaryDirectory() as scratch:
        notes = Path(scratch) / "notes.md"
        notes.write_text((release / "notes.md").read_text(encoding="utf-8") + "\n" + generated, encoding="utf-8")
        must(run, ["release", "edit", tag, "--repo", repository, "--notes-file", str(notes), "--target", source,
                   "--title", f"ish {version}", "--draft=false", "--latest"])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--release", required=True, type=Path)
    parser.add_argument("--prepared", required=True, type=Path)
    args = parser.parse_args(argv)
    publish(dict(os.environ), args.release, args.prepared, gh)
    return 0


if __name__ == "__main__":
    sys.exit(main())
