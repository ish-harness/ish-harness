#!/usr/bin/env python3
"""Install built NuGet/Maven artifacts into clean consumers and call Rust."""

from __future__ import annotations

import os
import pathlib
import subprocess
import tempfile


ROOT = pathlib.Path(__file__).resolve().parents[2]
NATIVE_LIBRARY = os.environ.get("ISH_NATIVE_LIBRARY")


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
        "Ish.Harness.0.1.2.nupkg",
        "Ish.Harness.AspNetCore.0.1.2.nupkg",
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
                "0.1.2",
                "--source",
                str(nuget_source),
            ],
            cwd=temp,
            env=nuget_env,
        )
        run(
            [
                "dotnet",
                "add",
                str(csharp / "csharp-consumer.csproj"),
                "package",
                "Ish.Harness.AspNetCore",
                "--version",
                "0.1.2",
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
            "var path = Environment.GetEnvironmentVariable(\"ISH_NATIVE_LIBRARY\")!;\n"
            "using var client = new IshClient(path);\n"
            "var digest = Crypto.Sha256(client, \"hello\");\n"
            "if (digest.Length != 64 || !digest.All(Uri.IsHexDigit)) "
            "throw new Exception(\"Installed NuGet package returned an invalid Rust digest.\");\n"
            "var adapter = new HttpAgentAdapter { Name = \"package-smoke\", "
            "RunAsync = (_, _) => ValueTask.FromResult<JsonNode?>(JsonValue.Create(\"ok\")) };\n"
            "await using var server = new AgentHttpServer(client, adapter, host: \"127.0.0.1\", port: 0);\n"
            "var address = await server.StartAsync();\n"
            "using var http = new HttpClient();\n"
            "var health = await http.GetFromJsonAsync<JsonNode>(new Uri(address, \"health\"));\n"
            "if (health?[\"status\"]?.GetValue<string>() != \"ok\") "
            "throw new Exception(\"Installed ASP.NET package did not serve the health route.\");\n",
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
  <dependencies><dependency><groupId>io.github.ish-harness</groupId><artifactId>ish-harness</artifactId><version>0.1.2</version></dependency></dependencies>
  <build><plugins><plugin><groupId>org.codehaus.mojo</groupId><artifactId>exec-maven-plugin</artifactId><version>3.5.0</version></plugin></plugins></build>
</project>
""",
            encoding="utf-8",
        )
        (source / "PackageSmoke.java").write_text(
            """package smoke;

import io.github.ishharness.IshClient;
import java.nio.file.Path;

public final class PackageSmoke {
  public static void main(String[] args) {
    try (var client = new IshClient(Path.of(System.getenv("ISH_NATIVE_LIBRARY")))) {
      if (!"crypto.sha256".equals(client.schema("crypto.sha256").path("operation").asText())) {
        throw new IllegalStateException("Installed Maven package returned an invalid Rust schema.");
      }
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
            package_jar = package_dir / "ish-harness-0.1.2.jar"
            package_pom = package_dir / "ish-harness-0.1.2.pom"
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
        "Clean base NuGet, ASP.NET Core NuGet, and Maven consumers loaded the "
        "shared Rust library successfully."
    )


if __name__ == "__main__":
    main()
