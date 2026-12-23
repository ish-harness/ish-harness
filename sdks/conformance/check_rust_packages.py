#!/usr/bin/env python3
"""Verify publishable workspace crates from Cargo's isolated package context.

Internal crates are not necessarily present in crates.io before the first
release. Temporary command-line patches let Cargo resolve those dependencies
from this checkout while it verifies each crate's packaged manifest and build.
This script only runs `cargo package`; it never publishes.
"""

from __future__ import annotations

import json
import pathlib
import subprocess
import sys
import tarfile


ROOT = pathlib.Path(__file__).resolve().parents[2]


def cargo_metadata() -> dict:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(result.stdout)


def published_dependencies(package: dict, workspace: set[str]) -> set[str]:
    """The workspace crates the published manifest of `package` names.

    Cargo leaves a dev-dependency without a version out of the published manifest, so it neither orders the
    crates nor has to be publishable (a crate that turns on its own test-only feature for its tests names itself so).
    """
    return {
        dependency["name"]
        for dependency in package["dependencies"]
        if dependency.get("path")
        and dependency["name"] in workspace
        and not (dependency.get("kind") == "dev" and dependency["req"] == "*")
    }


def main() -> int:
    metadata = cargo_metadata()
    workspace_ids = set(metadata["workspace_members"])
    all_packages = {package["name"]: package for package in metadata["packages"]}
    candidates = {
        name: package
        for name, package in all_packages.items()
        if package["id"] in workspace_ids and package.get("publish") != []
    }

    internal_dependencies: dict[str, set[str]] = {}
    for name, package in candidates.items():
        dependencies = published_dependencies(package, set(all_packages))
        unpublishable = dependencies - candidates.keys()
        if unpublishable:
            raise SystemExit(
                f"{name} depends on workspace crates excluded from publishing: "
                f"{', '.join(sorted(unpublishable))}"
            )
        internal_dependencies[name] = dependencies

    order: list[str] = []
    pending = set(candidates)
    while pending:
        ready = sorted(
            name for name in pending if internal_dependencies[name].issubset(order)
        )
        if not ready:
            raise SystemExit(
                "cycle in publishable workspace crate dependencies: "
                + ", ".join(sorted(pending))
            )
        order.extend(ready)
        pending.difference_update(ready)

    print(
        "Verifying Cargo packages in dependency order: " + " -> ".join(order),
        flush=True,
    )
    package_directory = pathlib.Path(metadata["target_directory"]) / "package"
    license_text = (ROOT / "LICENSE").read_bytes()
    for name in order:
        dependency_closure: set[str] = set()
        stack = list(internal_dependencies[name])
        while stack:
            dependency = stack.pop()
            if dependency in dependency_closure:
                continue
            dependency_closure.add(dependency)
            stack.extend(internal_dependencies[dependency])

        command = [
            "cargo",
            "package",
            "--quiet",
            "--package",
            name,
            "--allow-dirty",
            "--locked",
        ]
        for dependency in sorted(dependency_closure):
            manifest_dir = pathlib.Path(candidates[dependency]["manifest_path"]).parent
            relative_path = manifest_dir.relative_to(ROOT).as_posix()
            command.extend(
                [
                    "--config",
                    f'patch.crates-io.{dependency}.path="{relative_path}"',
                ]
            )

        print(f"Verifying package: {name}", flush=True)
        result = subprocess.run(command, cwd=ROOT)
        if result.returncode:
            return result.returncode
        package_name = f'{name}-{candidates[name]["version"]}'
        with tarfile.open(package_directory / f"{package_name}.crate", "r:gz") as archive:
            try:
                license_file = archive.extractfile(f"{package_name}/LICENSE")
            except KeyError:
                raise SystemExit(f"{package_name}.crate is missing LICENSE") from None
            if license_file is None or license_file.read() != license_text:
                raise SystemExit(f"{package_name}.crate LICENSE differs from the workspace LICENSE")

    print(
        f"Verified isolated package builds for {len(order)} workspace crates; "
        "nothing was published."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
