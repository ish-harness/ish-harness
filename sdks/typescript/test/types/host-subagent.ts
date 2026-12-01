import { HostSubagent, type AgentOptions, type SubagentDefinition } from "../../dist/index.js";

const hostChild = new HostSubagent({
  name: "reviewer",
  description: "Review source evidence",
  execute: async (task, context, signal) => ({ task, context, cancelled: signal?.aborted ?? false }),
});

const childDefinition: SubagentDefinition = {
  name: "parent",
  subagents: [hostChild],
};

const parentOptions: AgentOptions = {
  subagents: [childDefinition, hostChild],
};

void parentOptions;
