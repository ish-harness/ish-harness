import { HostSubagent, SubagentDefinition, type AgentRequest } from "../../dist/index.js";

const hostChild = new HostSubagent({
  name: "reviewer",
  description: "Review source evidence",
  execute: async (task, context, signal) => ({ task, context, cancelled: signal?.aborted ?? false }),
});

const childDefinition = new SubagentDefinition({ name: "parent" });

const parentOptions: Partial<AgentRequest> = {
  subagents: [childDefinition, hostChild],
};

void parentOptions;
