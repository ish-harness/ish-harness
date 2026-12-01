import type { StreamEvent } from "../../dist/index.js";

const complete: StreamEvent = {
  event_type: "token",
  data: { text: "hello" },
  event_id: "event-1",
  trace_id: "trace-1",
  session_id: "session-1",
  sequence: 1,
  tool_call_id: "tool-call-1",
};

// @ts-expect-error Rust stream events require both wire fields.
const missingData: StreamEvent = { event_type: "token" };
const unsupportedAlias: StreamEvent = {
  event_type: "token",
  data: null,
  // @ts-expect-error The Rust event schema has event_type, not type.
  type: "token",
};

void complete;
void missingData;
void unsupportedAlias;
