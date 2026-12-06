#!/usr/bin/env python3
"""Run independent per-platform SDK checks concurrently on one CI runner."""

from __future__ import annotations

import concurrent.futures
import os
import shutil
import subprocess
import sys
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]


def run(label: str, commands: list[list[str]], cwd: Path) -> tuple[str, int, str]:
    print(f"Starting {label} SDK checks", flush=True)
    output: list[str] = []
    for command in commands:
        try:
            result = subprocess.run(
                command,
                cwd=cwd,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                check=False,
            )
        except OSError as error:
            return label, 1, f"Could not start {' '.join(command)}: {error}"
        output.append(f"$ {' '.join(command)}\n{result.stdout}")
        if result.returncode:
            return label, result.returncode, "\n".join(output)
    return label, 0, "\n".join(output)


def export_java_package() -> None:
    source = Path.home() / ".m2/repository/io/github/ish-harness/ish-harness/0.1.2"
    destination = ROOT / "dist/java-package"
    destination.mkdir(parents=True, exist_ok=True)
    for name in ("ish-harness-0.1.2.jar", "ish-harness-0.1.2.pom"):
        shutil.copy2(source / name, destination / name)


def main() -> int:
    python = sys.executable
    maven = ["cmd", "/c", "mvn"] if os.name == "nt" else ["mvn"]
    npm = ["cmd", "/c", "npm"] if os.name == "nt" else ["npm"]
    checks: list[tuple[str, list[list[str]], Path]] = [
        (
            "TypeScript",
            [[*npm, "test"]],
            ROOT / "sdks/typescript",
        ),
        (
            "Go",
            [["go", "vet", "./..."], ["go", "test", "-v", "./..."]],
            ROOT / "sdks/go",
        ),
        (
            "C#",
            [
                ["dotnet", "run", "--project", "sdks/csharp/tests/Ish.Tests.csproj", "--configuration", "Release"],
                ["dotnet", "pack", "sdks/csharp/Ish.csproj", "--configuration", "Release", "--output", "dist/nuget"],
                ["dotnet", "pack", "sdks/csharp/aspnet/Ish.AspNetCore.csproj", "--configuration", "Release", "--output", "dist/nuget"],
            ],
            ROOT,
        ),
        (
            "Java",
            [[*maven, "-f", "sdks/java/pom.xml", "install"]],
            ROOT,
        ),
        (
            "Python wheel smoke",
            [["uv", "run", "--no-sync", "--python", "3.12", "python", "../c/scripts/smoke_installed_wheel.py"]],
            ROOT / "sdks/python",
        ),
    ]

    outcomes: dict[str, tuple[int, str]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(checks)) as executor:
        futures = [executor.submit(run, label, commands, cwd) for label, commands, cwd in checks]
        for future in concurrent.futures.as_completed(futures):
            label, code, output = future.result()
            outcomes[label] = (code, output)
            print(f"===== {label}: {'PASS' if code == 0 else 'FAIL'} =====", flush=True)
            print(output, flush=True)

    if any(code for code, _ in outcomes.values()):
        return 1

    export_java_package()
    smoke = subprocess.run(
        [python, "sdks/conformance/smoke_managed_packages.py"],
        cwd=ROOT,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        check=False,
    )
    print("===== Managed package consumers: " + ("PASS" if smoke.returncode == 0 else "FAIL") + " =====", flush=True)
    print(smoke.stdout, flush=True)
    return smoke.returncode


if __name__ == "__main__":
    raise SystemExit(main())
