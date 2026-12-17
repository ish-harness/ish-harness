"""The NuGet package packs with every platform's native library in its bundle, as the release does."""

import shutil
import subprocess
import zipfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
BUNDLE = {
    "linux-x86_64": "libish_core.so",
    "linux-aarch64": "libish_core.so",
    "macos-aarch64": "libish_core.dylib",
    "windows-x86_64": "ish_core.dll",
}


def dotnet_10_or_later() -> bool:
    if not shutil.which("dotnet"):
        return False
    sdks = subprocess.run(["dotnet", "--list-sdks"], capture_output=True, text=True).stdout.split()
    return any(word[0].isdigit() and int(word.split(".")[0]) >= 10 for word in sdks if "." in word)


@pytest.mark.skipif(not dotnet_10_or_later(), reason="needs a .NET 10 SDK, which the package targets")
def test_nuget_package_packs_every_platform_native_library(tmp_path):
    source = ROOT / "sdks/csharp"
    assert (source / "Ish.Harness.csproj").exists(), "run sdks/generator/generate.py first"
    work = tmp_path / "sdks/csharp"
    shutil.copytree(source, work, ignore=shutil.ignore_patterns("bin", "obj", "native-bundle", "tests", "conformance"))
    shutil.copy(ROOT / "LICENSE", tmp_path / "LICENSE")
    for platform, name in BUNDLE.items():
        (work / "native-bundle" / platform).mkdir(parents=True)
        (work / "native-bundle" / platform / name).write_bytes(b"native")
    subprocess.run(
        ["dotnet", "pack", "Ish.Harness.csproj", "--configuration", "Release", "--output", "out"],
        cwd=work, check=True, capture_output=True, text=True,
    )
    (package,) = (work / "out").glob("*.nupkg")
    names = set(zipfile.ZipFile(package).namelist())
    for platform, name in BUNDLE.items():
        assert f"contentFiles/any/net10.0/native/{platform}/{name}" in names
