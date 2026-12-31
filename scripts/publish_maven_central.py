#!/usr/bin/env python3
"""Publish the Java release to Maven Central without ever uploading a coordinate twice (standard library only).

    publish_maven_central.py decide --manifest M --prepared DIR --state FILE [--deployment-id ID]
    publish_maven_central.py record --manifest M --source-sha SHA --state FILE
    publish_maven_central.py upload --bundle ZIP --state FILE
    publish_maven_central.py wait --state FILE

A Central coordinate is immutable, and a release is visible on the mirror long after Central took it. `upload` saves the
deployment ID in FILE at once; the workflow keeps that file as an artifact, so a re-run asks Central about that deployment
instead of uploading again. `decide` writes `upload=true|false` and `wait=true|false` to $GITHUB_OUTPUT:

  * every file visible with this release's sha1: nothing to do (another file under the version fails the job);
  * a saved (or given) deployment ID: PUBLISHED is done, FAILED published nothing and is uploaded again, any other state is
    waited for;
  * no ID, but an earlier upload may exist: it may still be on its way (its answer was lost), and Central's Publisher API lists
    no deployments. So before anything else, for 30 minutes (as long as `wait` gives a deployment), ask whether Central has
    published the version and whether the mirror serves it; either ends the job with nothing uploaded;
  * no ID and Central says the version is published: the mirror is still indexing it; verify-registries waits;
  * then, some files visible: the publication is incomplete. The job fails: it cannot be uploaded again, so look at the
    deployment in the Central Portal;
  * then, nothing visible: upload.

Before the upload request, `record` writes `upload-started` (commit, version, time) beside FILE, and the workflow keeps it as
the artifact `ish-maven-upload-started-<version>` before it sends anything. So an earlier upload may exist when this run has
that record, when this is a re-run of the workflow run (its record may be lost), or when the repository holds that artifact of
any run; if GitHub cannot be asked, it may too.

Environment: MAVEN_CENTRAL_USERNAME, MAVEN_CENTRAL_PASSWORD (a Central Portal user token). `decide` also reads GH_TOKEN (with
`actions: read`) and the runner's GITHUB_REPOSITORY, GITHUB_RUN_ATTEMPT and GITHUB_API_URL.
"""

from __future__ import annotations

import argparse
import base64
import datetime
import http.client
import json
import os
import sys
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_release_registries as registries  # noqa: E402

API = "https://central.sonatype.com/api/v1/publisher"
NAMESPACE, NAME = "io.github.ish-harness", "ish-harness"
RUNNING = ("PENDING", "VALIDATING", "VALIDATED", "PUBLISHING")

# (method, url, headers, body) -> (status, body)
Send = Callable[[str, str, dict, "bytes | None"], tuple[int, bytes]]


def send(method: str, url: str, headers: dict, body: bytes | None) -> tuple[int, bytes]:
    request = urllib.request.Request(url, data=body, headers={"User-Agent": registries.USER_AGENT, **headers}, method=method)
    try:
        with urllib.request.urlopen(request, timeout=300) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def authorization() -> dict:
    user, password = os.environ.get("MAVEN_CENTRAL_USERNAME"), os.environ.get("MAVEN_CENTRAL_PASSWORD")
    if not user or not password:
        raise SystemExit("Maven Central user-token credentials are required.")
    return {"Authorization": "Bearer " + base64.b64encode(f"{user}:{password}".encode()).decode()}


def deployment(identifier: str, post: Send) -> dict:
    status, body = post("POST", f"{API}/status?id={identifier}", authorization(), None)
    if status != 200:
        raise SystemExit(f"Maven Central deployment {identifier}: unexpected answer HTTP {status}; nothing is uploaded.")
    return json.loads(body)


def is_published(version: str, post: Send) -> bool:
    status, body = post("GET", f"{API}/published?namespace={NAMESPACE}&name={NAME}&version={version}", authorization(), None)
    answer = json.loads(body).get("published") if status == 200 else None
    if not isinstance(answer, bool):
        raise SystemExit(f"Maven Central did not say whether {version} is published (HTTP {status}); nothing is uploaded.")
    return answer


def saved(state: Path) -> str:
    return state.read_text(encoding="utf-8").strip() if state.is_file() else ""


def record_path(state: Path) -> Path:
    return state.with_name("upload-started")


def record(manifest: dict, source_sha: str, state: Path) -> None:
    """That an upload is about to start, written before the request: whatever becomes of it, later attempts know."""
    now = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")
    path = record_path(state)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps({"commit": source_sha, "version": manifest["version"], "time": now}) + "\n", encoding="utf-8")


def earlier_upload(version: str, state: Path, send_request: Send) -> str:
    """Why an upload of `version` may have been sent before, or "" when it clearly has not."""
    if record_path(state).is_file():
        return "this run recorded that an upload was about to start"
    if os.environ.get("GITHUB_RUN_ATTEMPT") != "1":
        return "this is a re-run, and an earlier attempt may have uploaded without its record being kept"
    repository, token = os.environ.get("GITHUB_REPOSITORY"), os.environ.get("GH_TOKEN")
    if not repository or not token:
        return "GitHub cannot be asked about other release runs"
    api = os.environ.get("GITHUB_API_URL") or "https://api.github.com"
    headers = {"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"}
    try:
        status, body = send_request("GET", f"{api}/repos/{repository}/actions/artifacts?name=ish-maven-upload-started-{version}&per_page=1",
                                    headers, None)
        count = json.loads(body)["total_count"] if status == 200 else None
    except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError):
        count = None
    if count == 0:
        return ""
    if count is None:
        return "GitHub did not say whether another release run started an upload"
    return "another release run recorded that an upload of this version was about to start"


def decide(manifest: dict, prepared: Path, state: Path, given: str, get: registries.Fetch, post: Send,
           attempts: int = 30, seconds: float = 60) -> tuple[bool, bool]:
    """(upload, wait)."""
    version = manifest["version"]

    def served() -> registries.State:
        visible = registries.maven(manifest, prepared, get, "")
        if visible.different:
            raise SystemExit("\n".join(visible.different) + "\nMaven Central holds another build of this version; release a new version.")
        return visible

    visible = served()
    if not visible.missing:
        print(f"Maven Central already serves this release's {version}.")
        return False, False
    identifier = given or saved(state)
    if identifier:
        state.parent.mkdir(parents=True, exist_ok=True)
        state.write_text(identifier + "\n", encoding="utf-8")
        found = deployment(identifier, post).get("deploymentState")
        print(f"Maven Central deployment {identifier}: {found}")
        if found == "PUBLISHED":
            return False, False
        if found in RUNNING:
            return False, True
        if found != "FAILED" or len(visible.missing) != len(manifest["maven"]):
            raise SystemExit(f"Maven Central deployment {identifier} is {found} and {visible.missing} are not served; "
                             "look at it in the Central Portal. Nothing is uploaded.")
        state.unlink()
    elif reason := earlier_upload(version, state, post):
        # No ID, but maybe an upload all the same: give it the time to show before sending the coordinate again.
        print(f"An earlier upload of {version} may exist: {reason}.")
        for attempt in range(1, attempts + 1):
            if is_published(version, post):
                break
            print(f"No deployment ID is known and Central has not published {version}; waiting before an upload "
                  f"({attempt}/{attempts}).", flush=True)
            time.sleep(seconds)
            visible = served()
            if not visible.missing:
                print(f"Maven Central serves this release's {version}: an earlier upload arrived.")
                return False, False
    if is_published(version, post):
        print(f"Central has published {version}; its mirror still lacks {visible.missing}.")
        return False, False
    if len(visible.missing) != len(manifest["maven"]):
        raise SystemExit(f"The publication of {version} is incomplete: {visible.missing} are not served and Central does not report it "
                         "published. A coordinate is not uploaded twice; look at the deployment in the Central Portal.")
    return True, False


def upload(bundle: Path, state: Path, post: Send) -> str:
    boundary = uuid.uuid4().hex
    body = (f'--{boundary}\r\nContent-Disposition: form-data; name="bundle"; filename="{bundle.name}"\r\n'
            "Content-Type: application/octet-stream\r\n\r\n").encode() + bundle.read_bytes() + f"\r\n--{boundary}--\r\n".encode()
    headers = {**authorization(), "Content-Type": f"multipart/form-data; boundary={boundary}"}
    status, answer = post("POST", f"{API}/upload?publishingType=AUTOMATIC&name=ish-harness-java", headers, body)
    identifier = answer.decode().strip()
    if status not in (200, 201) or not identifier:
        raise SystemExit(f"Maven Central did not take the bundle: HTTP {status} {identifier}")
    state.parent.mkdir(parents=True, exist_ok=True)
    state.write_text(identifier + "\n", encoding="utf-8")
    print(f"Submitted the Java release bundle as deployment {identifier}.")
    return identifier


def wait(state: Path, post: Send, attempts: int = 120, seconds: float = 15) -> None:
    identifier = saved(state)
    if not identifier:
        raise SystemExit(f"{state} holds no deployment ID")
    for attempt in range(1, attempts + 1):
        answer = deployment(identifier, post)
        found = answer.get("deploymentState")
        if found == "PUBLISHED":
            print("Maven Central reports the Java release as PUBLISHED.")
            return
        if found not in RUNNING:
            raise SystemExit(f"Maven Central deployment {identifier} ended {found}: {json.dumps(answer, indent=2)}")
        print(f"Maven Central deployment {identifier}: {found} ({attempt}/{attempts}).", flush=True)
        time.sleep(seconds)
    raise SystemExit(f"Timed out waiting for Maven Central deployment {identifier}; re-run the job to ask about it again.")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for command in ("decide", "record", "upload", "wait"):
        sub = commands.add_parser(command)
        sub.add_argument("--state", type=Path, required=True)
        if command in ("decide", "record"):
            sub.add_argument("--manifest", type=Path, required=True)
        if command == "record":
            sub.add_argument("--source-sha", required=True)
        if command == "decide":
            sub.add_argument("--prepared", type=Path, required=True)
            sub.add_argument("--deployment-id", default="")
        if command == "upload":
            sub.add_argument("--bundle", type=Path, required=True)
    args = parser.parse_args(argv)
    if args.command == "record":
        record(json.loads(args.manifest.read_text(encoding="utf-8")), args.source_sha, args.state)
    elif args.command == "upload":
        upload(args.bundle, args.state, send)
    elif args.command == "wait":
        wait(args.state, send)
    else:
        manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
        uploads, waits = decide(manifest, args.prepared, args.state, args.deployment_id.strip(), registries.fetch, send)
        lines = f"upload={str(uploads).lower()}\nwait={str(waits).lower()}\n"
        print(lines, end="")
        if os.environ.get("GITHUB_OUTPUT"):
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as handle:
                handle.write(lines)
    return 0


if __name__ == "__main__":
    sys.exit(main())
