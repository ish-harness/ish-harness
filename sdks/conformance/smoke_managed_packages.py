#!/usr/bin/env python3
"""Install built NuGet/Maven artifacts into clean consumers and call Rust."""

from __future__ import annotations

import os
import pathlib
import subprocess
import tempfile
import tomllib


ROOT = pathlib.Path(__file__).resolve().parents[2]
NATIVE_LIBRARY = os.environ.get("ISH_NATIVE_LIBRARY")
# The single version source: [workspace.package] in the root Cargo.toml.
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]


def run(command: list[str], *, cwd: pathlib.Path, env: dict[str, str] | None = None) -> None:
    print("$ " + " ".join(command), flush=True)
    subprocess.run(command, cwd=cwd, env=env, check=True)


def main() -> None:
    if not NATIVE_LIBRARY or not pathlib.Path(NATIVE_LIBRARY).is_file():
        raise SystemExit("Set ISH_NATIVE_LIBRARY to the built Rust shared library.")

    nuget_source = pathlib.Path(
        os.environ.get("ISH_NUGET_PACKAGE_DIR", str(ROOT / "dist" / "nuget"))
    ).resolve()
    required_nugets = {
        f"Ish.Harness.{VERSION}.nupkg",
    }
    available_nugets = {package.name for package in nuget_source.glob("*.nupkg")}
    missing_nugets = required_nugets - available_nugets
    if missing_nugets:
        raise SystemExit(
            f"Missing NuGet packages in {nuget_source}: {sorted(missing_nugets)}"
        )

    with tempfile.TemporaryDirectory(prefix="ish-managed-package-smoke-") as temp_name:
        temp = pathlib.Path(temp_name)

        nuget_env = {**os.environ, "NUGET_PACKAGES": str(temp / "nuget-cache")}
        csharp = temp / "csharp-consumer"
        run(
            ["dotnet", "new", "console", "--framework", "net10.0", "--output", str(csharp), "--force", "--no-restore"],
            cwd=temp,
        )
        run(
            [
                "dotnet",
                "add",
                str(csharp / "csharp-consumer.csproj"),
                "package",
                "Ish.Harness",
                "--version",
                VERSION,
                "--source",
                str(nuget_source),
            ],
            cwd=temp,
            env=nuget_env,
        )
        (csharp / "Program.cs").write_text(
            "using System.Net.Http.Json;\n"
            "using System.Text.Json.Nodes;\n"
            "using Ish.Harness;\n"
            "using var detector = new CycleDetector(maxRepeatedCalls: 2);\n"
            "var first = detector.Record(\"lookup\");\n"
            "var second = detector.Record(\"lookup\");\n"
            "if (first.Cycle || !second.Cycle || second.RepeatedCalls != 2) "
            "throw new Exception(\"Installed NuGet package returned a wrong Rust cycle answer.\");\n"
            "var tool = new Tool(\"run\", \"Returns a smoke response.\", \"\", (arguments, cancellation) => \"ok\");\n"
            "var address = new HttpServer([tool]).Start();\n"
            "using var http = new HttpClient();\n"
            "var health = await http.GetFromJsonAsync<JsonNode>(new Uri(address.Url + \"/health\"));\n"
            "if (health?[\"status\"]?.GetValue<string>() != \"ok\") "
            "throw new Exception(\"Installed NuGet package did not serve the health route.\");\n",
            encoding="utf-8",
        )
        run(
            ["dotnet", "run", "--project", str(csharp), "--configuration", "Release"],
            cwd=temp,
            env=nuget_env,
        )

        java = temp / "java-consumer"
        source = java / "src" / "main" / "java" / "smoke"
        source.mkdir(parents=True)
        (java / "pom.xml").write_text(
            """<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0"
         xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
         xsi:schemaLocation="http://maven.apache.org/POM/4.0.0 https://maven.apache.org/xsd/maven-4.0.0.xsd">
  <modelVersion>4.0.0</modelVersion>
  <groupId>smoke</groupId><artifactId>ish-java-package-smoke</artifactId><version>1</version>
  <properties><maven.compiler.release>25</maven.compiler.release><project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>
  <dependencies><dependency><groupId>io.github.ish-harness</groupId><artifactId>ish-harness</artifactId><version>@VERSION@</version></dependency></dependencies>
  <build><plugins><plugin><groupId>org.codehaus.mojo</groupId><artifactId>exec-maven-plugin</artifactId><version>3.5.0</version></plugin></plugins></build>
</project>
""".replace("@VERSION@", VERSION),
            encoding="utf-8",
        )
        (source / "PackageSmoke.java").write_text(
            """package smoke;

import io.github.ishharness.CycleDetector;
import io.github.ishharness.CycleDetectorOptions;
import io.github.ishharness.HttpServer;
import io.github.ishharness.HttpServerOptionsInit;
import io.github.ishharness.Tool;

public final class PackageSmoke {
  public static void main(String[] args) {
    {
      var detector = new CycleDetector(new CycleDetectorOptions().withMaxRepeatedCalls(2L));
      var first = detector.record("lookup");
      var second = detector.record("lookup");
      if (first.getCycle() || !second.getCycle() || second.getRepeatedCalls() != 2L) {
        throw new IllegalStateException("Installed Maven package returned a wrong Rust cycle answer.");
      }
      detector.close();
      var tool = new Tool("run", "Returns a smoke response.", "", (arguments, cancellation) -> "ok");
      var address = new HttpServer(java.util.List.of(tool), new HttpServerOptionsInit()).start();
      try {
        var connection = (java.net.HttpURLConnection) new java.net.URL(address.getUrl() + "/health").openConnection();
        try (var reader = new java.io.BufferedReader(new java.io.InputStreamReader(connection.getInputStream()))) {
          if (!reader.lines().collect(java.util.stream.Collectors.joining()).contains("\\"status\\":\\"ok\\"")) {
            throw new IllegalStateException("Installed Maven package did not serve the health route.");
          }
        }
      } catch (java.io.IOException error) { throw new RuntimeException(error); }
    }
  }
}
""",
            encoding="utf-8",
        )
        maven_env = os.environ.copy()
        maven_env["MAVEN_OPTS"] = (
            maven_env.get("MAVEN_OPTS", "") + " --enable-native-access=ALL-UNNAMED"
        ).strip()
        # On Windows Maven is exposed as a .cmd launcher, which CreateProcess
        # cannot invoke directly with shell=False. Route only this command
        # through cmd.exe; Unix runners continue invoking mvn directly.
        maven_command = ["cmd", "/c", "mvn"] if os.name == "nt" else ["mvn"]
        maven_package_dir = os.environ.get("ISH_MAVEN_PACKAGE_DIR")
        if maven_package_dir:
            package_dir = pathlib.Path(maven_package_dir)
            package_jar = package_dir / f"ish-harness-{VERSION}.jar"
            package_pom = package_dir / f"ish-harness-{VERSION}.pom"
            if not package_jar.is_file() or not package_pom.is_file():
                raise SystemExit(
                    "The Java package smoke requires both the published JAR and POM "
                    f"in {package_dir}."
                )
            run(
                [
                    *maven_command,
                    "-q",
                    "install:install-file",
                    f"-Dfile={package_jar}",
                    f"-DpomFile={package_pom}",
                ],
                cwd=java,
                env=maven_env,
            )
        run(
            [
                *maven_command,
                "-q",
                "-f",
                str(java / "pom.xml"),
                "compile",
                "org.codehaus.mojo:exec-maven-plugin:3.5.0:java",
                "-Dexec.mainClass=smoke.PackageSmoke",
            ],
            cwd=java,
            env=maven_env,
        )

    print(
        "Clean NuGet and Maven consumers loaded the "
        "shared Rust library successfully."
    )


if __name__ == "__main__":
    main()
