import { Agent, IshClient, MetricsInterceptor, ModelProviders, type AgentRequest } from "../../dist/index.js";

// ModelProviders returns the agent.run model configuration (ops.ModelConfig); an agent takes it as its model, and an
// interceptor's observer() as a lifecycle observer, without conversion.
const ish = new IshClient();
const model = new ModelProviders(ish).anthropic({ model: "claude-3-5-sonnet", temperature: 0.2 });
const options: Partial<AgentRequest> = {
  model,
  speculative_draft_model: new ModelProviders(ish).openaiCompatible({ model: "draft", baseUrl: "http://localhost:1/v1" }),
  lifecycle_observers: [new MetricsInterceptor(ish).observer()],
};
void new Agent(ish, options).run("hi");
