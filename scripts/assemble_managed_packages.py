#!/usr/bin/env python3
"""Assemble the NuGet package and the Maven jars with every platform's bundled libish_core, as they are published.

    assemble_managed_packages.py --native DIR --out DIR

--native holds the tested libraries of CI's native build (scripts/build_native_library.py), one per platform, anywhere below DIR in a
folder named for the platform's CI artifact (ish-c-abi-<platform>/.../<file>). The script stages them where the packages bundle them
(sdks/csharp/native-bundle/<os>-<arch>/ and sdks/java/src/main/resources/native/<os>-<arch>/), runs `dotnet pack` and `mvn package`,
checks that every package carries every library byte for byte, and writes

    <out>/nuget/Ish.Harness.<version>.nupkg
    <out>/java/ish-harness-<version>.jar, -sources.jar, -javadoc.jar and .pom

CI runs it once; the clean-consumer smoke installs these files on every platform and the release publishes the same files.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import shutil
import subprocess
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# CI artifact platform -> (bundled <os>-<arch> folder, file).
PLATFORMS = {
    "linux-x86_64": ("linux-x86_64", "libish_core.so"),
    "linux-aarch64": ("linux-aarch64", "libish_core.so"),
    "macos-arm64": ("macos-aarch64", "libish_core.dylib"),
    "windows-x86_64": ("windows-x86_64", "ish_core.dll"),
}


def version() -> str:
    return tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def find_libraries(native: Path) -> dict[str, Path]:
    """The one library of each platform below <native>/ish-c-abi-<platform>/ (or <native>/<platform>/)."""
    found: dict[str, Path] = {}
    for platform, (_bundled, name) in PLATFORMS.items():
        roots = [native / f"ish-c-abi-{platform}", native / platform]
        matches = [path for root in roots if root.is_dir() for path in root.rglob(name) if path.is_file()]
        if len(matches) != 1:
            raise SystemExit(f"expected one {name} for {platform} under {native}, found {[str(m) for m in matches]}")
        found[platform] = matches[0]
    return found


def run(command: list[str], cwd: Path) -> None:
    print("$ " + " ".join(command), flush=True)
    subprocess.run(command, cwd=cwd, check=True)


def stage(libraries: dict[str, Path]) -> dict[str, str]:
    """Copies each library into both package trees (replacing what was there); answers <os>-<arch>/<file> -> sha256."""
    expected: dict[str, str] = {}
    csharp = ROOT / "sdks/csharp/native-bundle"
    java = ROOT / "sdks/java/src/main/resources/native"
    for tree in (csharp, java):
        if tree.exists():
            shutil.rmtree(tree)
    for platform, path in libraries.items():
        bundled, name = PLATFORMS[platform]
        for tree in (csharp, java):
            (tree / bundled).mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, tree / bundled / name)
        expected[f"{bundled}/{name}"] = sha256(path.read_bytes())
    return expected


def verify(archive: Path, prefix: str, expected: dict[str, str]) -> None:
    """Every expected library is in the archive under prefix, with the same sha256; no other native file is."""
    with zipfile.ZipFile(archive) as package:
        names = {name for name in package.namelist() if name.startswith(prefix) and not name.endswith("/")}
        wanted = {prefix + relative for relative in expected}
        if names != wanted:
            raise SystemExit(f"{archive.name}: native files {sorted(names)}, expected {sorted(wanted)}")
        for relative, digest in expected.items():
            if sha256(package.read(prefix + relative)) != digest:
                raise SystemExit(f"{archive.name}: {prefix}{relative} is not the tested library")
    print(f"{archive.name}: carries the {len(expected)} tested libraries under {prefix}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--native", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args(argv)
    release = version()
    expected = stage(find_libraries(args.native.resolve()))
    out = args.out.resolve()
    for folder in ("nuget", "java"):
        shutil.rmtree(out / folder, ignore_errors=True)
        (out / folder).mkdir(parents=True)

    run(["dotnet", "pack", "sdks/csharp/Ish.Harness.csproj", "--configuration", "Release", "--output", str(out / "nuget")], ROOT)
    nupkgs = sorted((out / "nuget").glob("*.nupkg"))
    if [p.name for p in nupkgs] != [f"Ish.Harness.{release}.nupkg"]:
        raise SystemExit(f"expected the one NuGet package Ish.Harness.{release}.nupkg, found {[p.name for p in nupkgs]}")
    verify(nupkgs[0], "contentFiles/any/net10.0/native/", expected)

    maven = ["cmd", "/c", "mvn"] if os.name == "nt" else ["mvn"]
    run([*maven, "-B", "-f", "sdks/java/pom.xml", "-DskipTests", "package"], ROOT)
    target = ROOT / "sdks/java/target"
    for suffix in ("", "-sources", "-javadoc"):
        shutil.copy2(target / f"ish-harness-{release}{suffix}.jar", out / "java")
    shutil.copy2(ROOT / "sdks/java/pom.xml", out / "java" / f"ish-harness-{release}.pom")
    verify(out / "java" / f"ish-harness-{release}.jar", "native/", expected)
    print(f"Assembled Ish.Harness {release} and ish-harness {release} with the libraries of {', '.join(PLATFORMS)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
