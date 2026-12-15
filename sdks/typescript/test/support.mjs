// Shared by the tests: one client over the native library the environment names (ISH_NATIVE_LIBRARY).
import { IshClient } from "../dist/index.js";

export const open = () => IshClient.open({});

/** A host model that answers `content` (and, when `calls` is given, first asks for those tool calls). */
export function scriptedModel(ish, replies) {
  const seen = [];
  const handler = ish.ModelHandler.blocking((request) => {
    seen.push(request);
    return replies[Math.min(seen.length - 1, replies.length - 1)];
  });
  return { handler, seen };
}
