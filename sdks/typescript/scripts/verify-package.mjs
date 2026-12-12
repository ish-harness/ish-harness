import { access, stat } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const sdkDirectory = fileURLToPath(new URL("../", import.meta.url));
const nativeDirectory = join(sdkDirectory, "native");
for (const filename of ["dist/index.js", "dist/index.d.ts", "dist/kernel.js", "dist/generated/native.js"]) {
  const path = join(sdkDirectory, filename);
  try {
    const metadata = await stat(path);
    if (!metadata.isFile() || metadata.size === 0) {
      throw new Error(`${path} is empty or is not a regular file`);
    }
  } catch (error) {
    throw new Error(
      `Cannot pack the TypeScript SDK: missing compiled output ${filename}. Run ` +
        "`npm run build` before packing.",
      { cause: error },
    );
  }
}

const platforms = ["darwin-arm64", "linux-x64", "linux-arm64", "win32-x64"];

for (const platform of platforms) {
  const directory = join(nativeDirectory, platform);
  const coreName = platform.startsWith("darwin-")
    ? "libish_core.dylib"
    : platform.startsWith("win32-")
      ? "ish_core.dll"
      : "libish_core.so";
  for (const filename of [coreName]) {
    const path = join(directory, filename);
    try {
      await access(path);
      const metadata = await stat(path);
      if (!metadata.isFile() || metadata.size === 0) {
        throw new Error(`${path} is empty or is not a regular file`);
      }
    } catch (error) {
      throw new Error(
        `Cannot pack a cross-platform TypeScript SDK: missing ${platform}/${filename}. ` +
          "Assemble the native artifacts from all CI platform builds first.",
        { cause: error },
      );
    }
  }
}

console.log("TypeScript package contains libish_core artifacts for all supported platforms.");
