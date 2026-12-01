import { IshClient } from "../dist/index.js";

const ish = new IshClient();
try {
  const version = ish.abiVersion;
  const digest = ish.invoke("crypto.sha256", { text: "hello from TypeScript" });
  console.log(`ISH ABI ${version.major}.${version.minor}`);
  console.log(`SHA-256: ${digest.sha256}`);
  const catalog = ish.invoke("abi.schema");
  console.log(
    `Schema catalog loaded: ${Object.keys(catalog).length} top-level fields`,
  );
} finally {
  ish.close();
}
