import { copyFile, mkdir, rm } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { join } from "node:path";

const sdkDirectory = fileURLToPath(new URL("../", import.meta.url));
const repositoryRoot = fileURLToPath(new URL("../../../", import.meta.url));
const build = spawnSync("cargo", ["build", "-p", "ish-core", "--release", "--locked"], {
  cwd: repositoryRoot,
  stdio: "inherit",
});
if (build.status !== 0) process.exit(build.status ?? 1);

const coreName = process.platform === "win32"
  ? "ish_core.dll"
  : process.platform === "darwin"
    ? "libish_core.dylib"
    : "libish_core.so";
const platformDirectory = `${process.platform}-${process.arch}`;
const outputDirectory = join(sdkDirectory, "native", platformDirectory);
await mkdir(outputDirectory, { recursive: true });
const coreDestination = join(outputDirectory, coreName);
// Replacing in place preserves the old inode and macOS can retain its cached
// code-signature page hashes. Remove each prior artifact before copying the
// freshly copied build, which is signed below, so Node validates the new signature.
await rm(coreDestination, { force: true });
await copyFile(join(process.env.CARGO_TARGET_DIR || join(repositoryRoot, "target"), "release", coreName), coreDestination);
if (process.platform === "darwin") {
  // Koffi loads the shared runtime through dlopen. Re-sign Rust's linker-signed
  // Mach-O outputs so macOS verifies their executable pages when Node loads them.
  // Sign only the copies shipped with this SDK: target/release/libish_core is
  // shared with the other SDKs and the conformance runner, and a hardened-runtime
  // signature on it gets other hosts (for example a hardened dotnet) killed with
  // "Code Signature Invalid" when the library generates code at runtime.
  for (const artifactPath of [coreDestination]) {
    const sign = spawnSync(
      "codesign",
      ["--force", "--sign", "-", "--options", "runtime", "--timestamp=none", artifactPath],
      { cwd: repositoryRoot, stdio: "inherit" },
    );
    if (sign.status !== 0) process.exit(sign.status ?? 1);
  }
}
console.log(`Built ${platformDirectory} TypeScript runtime at ${outputDirectory}`);
