package tests

// Mutation probes for the MetricsInterceptor, OTelInterceptor, McpClient, McpToolSet and ModelProviders facades.

import (
	"path/filepath"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

var fmOtelLifecycle = []map[string]any{
	{"event": "before_model", "context": map[string]any{"trace_id": "0123456789abcdef0123456789abcdef", "span_id": "0123456789abcdef", "entity_type": "model", "entity_name": "model-x", "duration_ms": 7.0}},
	{"event": "after_model", "context": map[string]any{"trace_id": "0123456789abcdef0123456789abcdef", "span_id": "0123456789abcdef", "entity_type": "model", "entity_name": "model-x", "duration_ms": 7.0}},
}

// metrics has one model call of 2.5 ms, one tool call of 4 ms and one error recorded.
func (e *fmEnv) metrics() *ish.MetricsInterceptor {
	m, err := ish.NewMetricsInterceptor(e.c)
	e.must(err)
	e.t.Cleanup(func() { _ = m.Close() })
	e.must(m.RecordCall(ish.MetricsRecordCallRequest{EntityType: ptr("model"), DurationMs: ptr(2.5)}))
	e.must(m.OnLifecycle(ish.MetricsOnLifecycleRequest{Request: map[string]any{"event": "after_tool", "context": map[string]any{"entity_type": "tool", "duration_ms": 4.0}}}))
	e.must(m.RecordError())
	return m
}

// otel is an in-memory exporter that has exported one model span.
func (e *fmEnv) otel() *ish.OTelInterceptor {
	o, err := ish.NewOTelInterceptor(e.c, ish.OtelExporterCreateRequest{ServiceName: ptr("probe"), Headers: map[string]string{"x-probe": "kept"},
		ExportToMemory: ptr(true), Genai: ptr(true)})
	e.must(err)
	e.t.Cleanup(func() { _ = o.Close() })
	for _, request := range fmOtelLifecycle {
		e.must(o.OnLifecycle(ish.OtelExporterOnLifecycleRequest{Request: request}))
	}
	return o
}

// mcpStart launches the conformance MCP stdio peer.
func (e *fmEnv) mcpStart() ish.McpTransportStartRequest {
	server, err := filepath.Abs("../../conformance/fixtures/mcp_stdio_server.py")
	e.must(err)
	return ish.McpTransportStartRequest{Command: []string{"python3", server}, Timeout: ptr(5.0)}
}

func (e *fmEnv) mcp() *ish.McpClient {
	m, err := ish.NewMcpClient(e.c, e.mcpStart())
	e.must(err)
	e.t.Cleanup(func() { _ = m.Close() })
	return m
}

func fmObservabilityMcpProbes(P map[string]fmProbe) {
	// ---------------- MetricsInterceptor ----------------
	P["MetricsInterceptor.on_lifecycle"] = func(e *fmEnv) (any, error) {
		return nil, e.metrics().OnLifecycle(ish.MetricsOnLifecycleRequest{Request: map[string]any{"event": "tool_error", "context": map[string]any{}}})
	}
	P["MetricsInterceptor.record_call"] = func(e *fmEnv) (any, error) {
		return nil, e.metrics().RecordCall(ish.MetricsRecordCallRequest{EntityType: ptr("tool"), DurationMs: ptr(1.0)})
	}
	P["MetricsInterceptor.record_error"] = func(e *fmEnv) (any, error) { return nil, e.metrics().RecordError() }
	P["MetricsInterceptor.snapshot"] = func(e *fmEnv) (any, error) { return e.metrics().Snapshot() }
	P["MetricsInterceptor.metrics"] = func(e *fmEnv) (any, error) { return e.metrics().Metrics() }
	P["MetricsInterceptor.call_counts"] = func(e *fmEnv) (any, error) { return e.metrics().CallCounts() }
	P["MetricsInterceptor.errors_count"] = func(e *fmEnv) (any, error) { return e.metrics().ErrorsCount() }
	P["MetricsInterceptor.total_duration_ms"] = func(e *fmEnv) (any, error) { return e.metrics().TotalDurationMs() }
	P["MetricsInterceptor.observer"] = func(e *fmEnv) (any, error) {
		o, err := e.metrics().Observer(ish.MetricsObserverRequest{Events: []ish.MetricsObserverRequestEventsItem{"after_model"},
			EntityTypes: []ish.MetricsObserverRequestEntityTypesItem{"model"}})
		return []any{o.Kind, o.Events, o.EntityTypes}, err
	}
	// ---------------- OTelInterceptor ----------------
	P["OTelInterceptor.on_lifecycle"] = func(e *fmEnv) (any, error) {
		return nil, e.otel().OnLifecycle(ish.OtelExporterOnLifecycleRequest{Request: fmOtelLifecycle[1]})
	}
	P["OTelInterceptor.exported_spans"] = func(e *fmEnv) (any, error) {
		return e.otel().ExportedSpans()
	}
	P["OTelInterceptor.observer"] = func(e *fmEnv) (any, error) {
		o, err := e.otel().Observer(ish.OtelExporterObserverRequest{EntityTypes: []ish.OtelExporterObserverRequestEntityTypesItem{"model"}})
		return []any{o.Kind, o.Events, o.EntityTypes}, err
	}
	P["OTelInterceptor.describe"] = func(e *fmEnv) (any, error) { return e.otel().Describe() }
	P["OTelInterceptor.headers"] = func(e *fmEnv) (any, error) { return e.otel().Headers() }
	// ---------------- McpClient ----------------
	P["McpClient.list_tools"] = func(e *fmEnv) (any, error) { return e.mcp().ListTools() }
	P["McpClient.call_tool"] = func(e *fmEnv) (any, error) {
		return e.mcp().CallTool(ish.McpTransportCallToolRequest{Name: "echo", Arguments: map[string]any{"value": 3}})
	}
	P["McpClient.list_resources"] = func(e *fmEnv) (any, error) { return e.mcp().ListResources() }
	P["McpClient.read_resource"] = func(e *fmEnv) (any, error) {
		return e.mcp().ReadResource(ish.McpTransportReadResourceRequest{Uri: "memo://greeting"})
	}
	P["McpClient.list_prompts"] = func(e *fmEnv) (any, error) { return e.mcp().ListPrompts() }
	P["McpClient.get_prompt"] = func(e *fmEnv) (any, error) {
		return e.mcp().GetPrompt(ish.McpTransportGetPromptRequest{Name: "greet", Arguments: map[string]string{"who": "ada"}})
	}
	P["McpClient.request"] = func(e *fmEnv) (any, error) {
		return e.mcp().Request(ish.McpTransportRequestRequest{Method: "ping"})
	}
	P["McpClient.notify"] = func(e *fmEnv) (any, error) {
		return nil, e.mcp().Notify(ish.McpTransportNotifyRequest{Method: "notifications/progress", Params: map[string]any{"token": "probe"}})
	}
	P["McpClient.agent_tools"] = func(e *fmEnv) (any, error) {
		tools, err := e.mcp().AgentTools()
		names := []string{}
		for _, tool := range tools {
			names = append(names, tool.Name)
		}
		return names, err
	}
	// ---------------- McpToolSet ----------------
	P["McpToolSet.tools"] = func(e *fmEnv) (any, error) {
		set, err := ish.NewMcpToolSet(e.c, e.mcpStart(), nil)
		e.must(err)
		defer set.Close()
		tools, err := set.Tools()
		names := []string{}
		for _, tool := range tools {
			names = append(names, tool.Name)
		}
		return names, err
	}
	// ---------------- ModelProviders ----------------
	P["ModelProviders.anthropic"] = func(e *fmEnv) (any, error) {
		return ish.NewModelProviders(e.c).Anthropic(ish.ModelConfigRequest{Model: ptr("claude-sonnet-4-5"), MaxOutputTokens: ptr(int64(256))})
	}
	P["ModelProviders.gemini"] = func(e *fmEnv) (any, error) {
		return ish.NewModelProviders(e.c).Gemini(ish.ModelConfigRequest{Model: ptr("gemini-2.5-flash"), Temperature: ptr(0.5)})
	}
	P["ModelProviders.openai_chat"] = func(e *fmEnv) (any, error) {
		return ish.NewModelProviders(e.c).OpenaiChat(ish.ModelConfigRequest{Model: ptr("gpt-4.1-mini"), RetryAttempts: ptr(int64(2))})
	}
	P["ModelProviders.openai_responses"] = func(e *fmEnv) (any, error) {
		return ish.NewModelProviders(e.c).OpenaiResponses(ish.ModelConfigRequest{Model: ptr("gpt-4.1"), Store: ptr(false)})
	}
	P["ModelProviders.openai_compatible"] = func(e *fmEnv) (any, error) {
		return ish.NewModelProviders(e.c).OpenaiCompatible(ish.ModelConfigRequest{Model: ptr("llama3"), BaseUrl: ptr("http://localhost:11434/v1")})
	}
	P["ModelProviders.resolve"] = func(e *fmEnv) (any, error) {
		return ish.NewModelProviders(e.c).Resolve(ish.ModelConfigRequest{Model: ptr("claude-3-5-haiku")})
	}
}
