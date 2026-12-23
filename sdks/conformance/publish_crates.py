#!/usr/bin/env python3
"""Publish the publishable Rust workspace crates in dependency order.

The script is resumable: exact versions already on crates.io are skipped, while
other registry errors fail closed. Use --dry-run to inspect the order without
requiring registry credentials or uploading packages.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import subprocess
import sys
import time
import urllib.error
import urllib.request


ROOT = pathlib.Path(__file__).resolve().parents[2]


def workspace_packages() -> tuple[dict[str, dict], dict[str, set[str]]]:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    metadata = json.loads(result.stdout)
    workspace_ids = set(metadata["workspace_members"])
    packages = {
        package["name"]: package
        for package in metadata["packages"]
        if package["id"] in workspace_ids and package.get("publish") != []
    }
    # A path-only dev-dependency is removed from the published manifest, so it never constrains
    # the order (a crate may dev-depend on itself to switch on a test feature).
    dependencies = {
        name: {
            dependency["name"]
            for dependency in package["dependencies"]
            if dependency.get("path")
            and dependency.get("kind") != "dev"
            and dependency["name"] in packages
        }
        for name, package in packages.items()
    }

    order: list[str] = []
    pending = set(packages)
    while pending:
        ready = sorted(name for name in pending if dependencies[name].issubset(order))
        if not ready:
            raise RuntimeError(
                "cycle in publishable workspace dependencies: "
                + ", ".join(sorted(pending))
            )
        order.extend(ready)
        pending.difference_update(ready)
    return packages, {name: dependencies[name] for name in order}


def version_on_registry(name: str, version: str) -> bool:
    url = f"https://crates.io/api/v1/crates/{name}/{version}"
    request = urllib.request.Request(
        url,
        headers={"User-Agent": "ish-harness-crate-release/1.0 (https://github.com/ish-harness/ish-harness)"},
    )
    for attempt in range(5):
        try:
            with urllib.request.urlopen(request, timeout=20) as response:
                payload = json.load(response)
            if payload.get("version", {}).get("yanked"):
                raise RuntimeError(f"{name} {version} exists but is yanked")
            return True
        except urllib.error.HTTPError as error:
            if error.code == 404:
                return False
            if error.code not in (429, 500, 502, 503, 504) or attempt == 4:
                raise RuntimeError(f"crates.io lookup failed for {name} {version}: {error}") from error
        except (TimeoutError, urllib.error.URLError) as error:
            if attempt == 4:
                raise RuntimeError(f"crates.io lookup failed for {name} {version}: {error}") from error
        time.sleep(2 * (attempt + 1))
    raise AssertionError("unreachable")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="show dependency order and registry status without publishing",
    )
    parser.add_argument(
        "--expected-version",
        help="fail unless every publishable workspace crate uses this version",
    )
    args = parser.parse_args()

    packages, dependencies = workspace_packages()
    order = list(dependencies)
    print("Crates.io release order: " + " -> ".join(order), flush=True)
    if args.expected_version:
        mismatched = sorted(
            f"{name}={packages[name]['version']}"
            for name in order
            if packages[name]["version"] != args.expected_version
        )
        if mismatched:
            raise RuntimeError(
                f"release tag expects version {args.expected_version}; mismatched crates: "
                + ", ".join(mismatched)
            )

    if args.dry_run:
        for name in order:
            package = packages[name]
            print(f"DRY RUN {name} {package['version']}")
        return 0

    if not os.environ.get("CARGO_REGISTRY_TOKEN"):
        raise RuntimeError(
            "CARGO_REGISTRY_TOKEN is missing. Add a crates.io publish-new API token "
            "as a secret in the GitHub crates-io environment before publishing the first versions."
        )

    for name in order:
        version = packages[name]["version"]
        if version_on_registry(name, version):
            print(f"SKIP {name} {version}: already published", flush=True)
            continue

        command = [
            "cargo",
            "publish",
            "--locked",
            "--no-verify",
            # The SDK sources are generated in the release job, not committed.
            "--allow-dirty",
            "--package",
            name,
        ]
        for attempt in range(6):
            print(f"Publishing {name} {version} (attempt {attempt + 1}/6)", flush=True)
            result = subprocess.run(command, cwd=ROOT)
            if result.returncode == 0:
                break
            if attempt == 5:
                return result.returncode
            # crates.io index propagation can lag the successful upload of an
            # internal dependency. Recheck before retrying the next package.
            time.sleep(15 * (attempt + 1))
        print(f"PUBLISHED {name} {version}", flush=True)

    print(f"Published or confirmed all {len(order)} workspace crate versions.")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (RuntimeError, subprocess.CalledProcessError) as error:
        print(f"error: {error}", file=sys.stderr)
        sys.exit(1)
