import { copyFile, mkdir, rm } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { join } from "node:path";

const sdkDirectory = fileURLToPath(new URL("../", import.meta.url));
const repositoryRoot = fileURLToPath(new URL("../../../", import.meta.url));
const build = spawnSync("cargo", ["build", "-p", "ish-core", "-p", "ish-node", "--release", "--locked"], {
  cwd: repositoryRoot,
  stdio: "inherit",
});
if (build.status !== 0) process.exit(build.status ?? 1);

const addonName = process.platform === "win32"
  ? "ish_node.dll"
  : process.platform === "darwin"
    ? "libish_node.dylib"
    : "libish_node.so";
const coreName = process.platform === "win32"
  ? "ish_core.dll"
  : process.platform === "darwin"
    ? "libish_core.dylib"
    : "libish_core.so";
const platformDirectory = `${process.platform}-${process.arch}`;
const outputDirectory = join(sdkDirectory, "native", platformDirectory);
if (process.platform === "darwin") {
  // Koffi loads the shared runtime through dlopen. Re-sign Rust's linker-signed
  // Mach-O outputs so macOS verifies their executable pages when Node loads them.
  for (const libraryName of [coreName, addonName]) {
    const libraryPath = join(repositoryRoot, "target", "release", libraryName);
    const sign = spawnSync(
      "codesign",
      ["--force", "--sign", "-", "--options", "runtime", "--timestamp=none", libraryPath],
      { cwd: repositoryRoot, stdio: "inherit" },
    );
    if (sign.status !== 0) process.exit(sign.status ?? 1);
  }
}
await mkdir(outputDirectory, { recursive: true });
const addonDestination = join(outputDirectory, "ish_node.node");
const coreDestination = join(outputDirectory, coreName);
// Replacing in place preserves the old inode and macOS can retain its cached
// code-signature page hashes. Remove each prior artifact before copying the
// freshly signed build so Node validates the new signature.
await rm(addonDestination, { force: true });
await rm(coreDestination, { force: true });
await copyFile(join(repositoryRoot, "target", "release", addonName), addonDestination);
await copyFile(join(repositoryRoot, "target", "release", coreName), coreDestination);
console.log(`Built ${platformDirectory} TypeScript runtime at ${outputDirectory}`);
