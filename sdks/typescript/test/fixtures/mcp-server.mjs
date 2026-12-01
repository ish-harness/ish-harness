import { createInterface } from "node:readline";

const input = createInterface({ input: process.stdin });
input.on("line", (line) => {
  const message = JSON.parse(line);
  if (message.id === undefined) return;
  const result =
    message.method === "server/discover"
      ? { supportedVersions: ["2026-07-28"] }
      : message.method === "tools/list"
        ? { tools: [{ name: "echo", description: "Echo input" }] }
        : message.method === "tools/call"
          ? { content: [{ type: "text", text: "shared transport works" }] }
          : {};
  process.stdout.write(
    `${JSON.stringify({ jsonrpc: "2.0", id: message.id, result })}\n`,
  );
});
