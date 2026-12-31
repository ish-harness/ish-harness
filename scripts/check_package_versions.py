#!/usr/bin/env python3
"""Every package version is the workspace version ([workspace.package] version in the root Cargo.toml).

The crates take it with `version.workspace = true` and pin their workspace dependencies to it; the generator writes it into the npm,
NuGet, Maven and Python packages (package.json, Ish.Harness.csproj, pom.xml, ish/__init__.py, from which hatch reads the wheel's
version: pyproject.toml declares the version dynamic). The committed lock files repeat it (package-lock.json) or leave it out
(uv.lock records a dynamic version as such). Run after `python3 sdks/generator/generate.py`.
"""

from __future__ import annotations

import json
import re
import sys
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def workspace_version(root: Path = ROOT) -> str:
    return tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]


def crate_problems(root: Path, version: str) -> list[str]:
    problems = []
    workspace = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    members = sorted(path.parent.relative_to(root).as_posix() for pattern in workspace["workspace"]["members"]
                     for path in root.glob(f"{pattern}/Cargo.toml"))
    names = {tomllib.loads((root / m / "Cargo.toml").read_text(encoding="utf-8"))["package"]["name"] for m in members}
    for member in members:
        manifest = tomllib.loads((root / member / "Cargo.toml").read_text(encoding="utf-8"))
        package = manifest["package"]
        if package.get("version") != {"workspace": True}:
            problems.append(f"{member}/Cargo.toml: version must be `version.workspace = true`, found {package.get('version')!r}")
        for table in ("dependencies", "dev-dependencies", "build-dependencies"):
            for name, spec in manifest.get(table, {}).items():
                if name in names and isinstance(spec, dict) and "version" in spec and spec["version"] not in (version, f"={version}"):
                    problems.append(f"{member}/Cargo.toml: [{table}] {name} pins {spec['version']}, not {version}")
    return problems


def python_problems(root: Path, version: str) -> list[str]:
    problems = []
    project = tomllib.loads((root / "sdks/python/pyproject.toml").read_text(encoding="utf-8"))
    if "version" in project["project"] or "version" not in project["project"].get("dynamic", []):
        problems.append("sdks/python/pyproject.toml: the version must be dynamic (read from the generated package), not written in")
    source = project.get("tool", {}).get("hatch", {}).get("version", {}).get("path")
    if source != "src/ish/__init__.py":
        problems.append(f"sdks/python/pyproject.toml: [tool.hatch.version] path must be src/ish/__init__.py, found {source!r}")
    init = root / "sdks/python/src/ish/__init__.py"
    found = re.search(r'(?m)^__version__ = "([^"]+)"$', init.read_text(encoding="utf-8")) if init.is_file() else None
    if not found or found.group(1) != version:
        problems.append(f"sdks/python/src/ish/__init__.py: __version__ is {found.group(1) if found else None}, not {version} (run the generator)")
    lock = tomllib.loads((root / "sdks/python/uv.lock").read_text(encoding="utf-8"))
    for package in lock.get("package", []):
        if package["name"] == "ish-harness" and package.get("version") not in (None, version):
            problems.append(f"sdks/python/uv.lock: ish-harness is locked at {package['version']}, not {version}")
    return problems


def generated_problems(root: Path, version: str) -> list[str]:
    problems = []
    package = json.loads((root / "sdks/typescript/package.json").read_text(encoding="utf-8"))
    if package.get("version") != version:
        problems.append(f"sdks/typescript/package.json: version {package.get('version')}, not {version}")
    lock = json.loads((root / "sdks/typescript/package-lock.json").read_text(encoding="utf-8"))
    for where, value in (("version", lock.get("version")), ('packages[""].version', lock.get("packages", {}).get("", {}).get("version"))):
        if value != version:
            problems.append(f"sdks/typescript/package-lock.json: {where} {value}, not {version}")
    csproj = ET.parse(root / "sdks/csharp/Ish.Harness.csproj").getroot()
    versions = [element.text for element in csproj.iter("Version")]
    if versions != [version]:
        problems.append(f"sdks/csharp/Ish.Harness.csproj: Version {versions}, not {version}")
    pom = ET.parse(root / "sdks/java/pom.xml").getroot()
    pom_version = pom.findtext("{http://maven.apache.org/POM/4.0.0}version")
    if pom_version != version:
        problems.append(f"sdks/java/pom.xml: version {pom_version}, not {version}")
    return problems


def main() -> int:
    version = workspace_version()
    problems = crate_problems(ROOT, version) + python_problems(ROOT, version) + generated_problems(ROOT, version)
    for problem in problems:
        print(f"check_package_versions: {problem}", file=sys.stderr)
    if problems:
        return 1
    print(f"check_package_versions: every crate and SDK package is version {version}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
