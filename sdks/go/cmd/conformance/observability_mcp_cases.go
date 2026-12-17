package main

// observability_mcp_cases.go runs the MetricsInterceptor, OTelInterceptor, McpClient and McpToolSet facade cases
// through the generated facades.

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"sort"
	"time"

	gen "github.com/ish-harness/ish-harness/sdks/go/ish"
)

func lifecycleRequests(testCase map[string]any) []map[string]any {
	var out []map[string]any
	for _, item := range asSlice(testCase["lifecycle_requests"]) {
		out = append(out, asMap(item))
	}
	return out
}

func mcpServerCommand() ([]string, error) {
	var command []string
	err := json.Unmarshal([]byte(os.Getenv("ISH_CONFORMANCE_MCP_SERVER_COMMAND")), &command)
	return command, err
}

func fieldList(items []any, field string) []any {
	out := []any{}
	for _, item := range items {
		out = append(out, asMap(item)[field])
	}
	return out
}

func runObservabilityMcpFacadeSection(client *IshClient, testCase map[string]any, kind, mockURL string) (_ map[string]any, closeErr error) {
	c := client.c
	switch kind {
	case "metrics_interceptor_facade":
		metrics, err := gen.MetricsInterceptor{}.Create(c, gen.MetricsCreateRequest{})
		if err != nil {
			return nil, err
		}
		for _, request := range lifecycleRequests(testCase) {
			if err := metrics.OnLifecycle(gen.MetricsOnLifecycleRequest{Request: request}); err != nil {
				return nil, err
			}
		}
		duration := 2.5
		if err := metrics.RecordCall(gen.MetricsRecordCallRequest{EntityType: ptr("model"), DurationMs: &duration}); err != nil {
			return nil, err
		}
		if err := metrics.RecordError(gen.MetricsRecordErrorRequest{}); err != nil {
			return nil, err
		}
		snapshot, err := metrics.Snapshot(gen.MetricsSnapshotRequest{})
		if err != nil {
			return nil, err
		}
		full, calls, errorsCount, total := snapshot, snapshot.Calls, snapshot.Errors, snapshot.TotalDurationMs
		observer, err := metrics.Observer(gen.MetricsObserverRequest{
			Events:      []gen.ObservedEvent{"after_model"},
			EntityTypes: []gen.ObservedEntityType{"model"},
		})
		if err != nil {
			return nil, err
		}
		unfiltered, err := metrics.Observer(gen.MetricsObserverRequest{})
		if err != nil {
			return nil, err
		}
		keys := []string{}
		for key := range asMap(plain(unfiltered.Observer)) {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		metricsHandle := hid(metrics)
		if err := metrics.Close(); err != nil {
			return nil, err
		}
		_, closedErr := invoke(client, "metrics.snapshot", map[string]any{"handle": metricsHandle})
		return map[string]any{
			"snapshot": plain(snapshot), "metrics": plain(full), "call_counts": plain(calls),
			"errors_count": errorsCount, "total_duration_ms": total,
			"observer_kind": plain(observer.Observer.Kind), "observer_events": plain(observer.Observer.Events),
			"observer_entity_types": plain(observer.Observer.EntityTypes), "observer_handle_matches": val(observer.Observer.Handle) == metricsHandle,
			"unfiltered_observer_keys": keys, "closed_rejected": closedErr != nil,
		}, nil
	case "otel_interceptor_facade":
		yes := true
		exporter, err := gen.OTelInterceptor{}.Create(c, gen.OtelExporterCreateRequest{
			ServiceName: ptr("conformance-otel-facade"), Headers: map[string]string{"x-facade": "kept"},
			TraceExportData: ptr("full"), ExportToMemory: &yes, Genai: &yes,
		})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, exporter)
		preset, err := gen.OTelInterceptor{}.Create(c, gen.OtelExporterCreateRequest{Preset: ptr("langtrace"), ApiKey: ptr("trace-token"), ExportToMemory: &yes})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, preset)
		for _, request := range lifecycleRequests(testCase) {
			if err := exporter.OnLifecycle(gen.OtelExporterOnLifecycleRequest{Request: request}); err != nil {
				return nil, err
			}
		}
		described, err := exporter.Describe(gen.OtelExporterDescribeRequest{})
		if err != nil {
			return nil, err
		}
		spans, err := exporter.ExportedSpans(gen.OtelExporterSpansRequest{})
		if err != nil {
			return nil, err
		}
		observer, err := exporter.Observer(gen.OtelExporterObserverRequest{EntityTypes: []gen.ObservedEntityType{"model"}})
		if err != nil {
			return nil, err
		}
		presetDescribed, err := preset.Describe(gen.OtelExporterDescribeRequest{})
		if err != nil {
			return nil, err
		}
		return map[string]any{
			"endpoint": plain(exporter.Endpoint()), "service_name": plain(exporter.ServiceName()), "trace_export_data": plain(exporter.TraceExportData()),
			"export_to_memory": plain(exporter.ExportToMemory()), "disabled": plain(exporter.Disabled()), "genai": plain(exporter.Genai()),
			"preset": plain(exporter.Preset()), "headers": plain(described.Headers),
			"describe_service_name": described.ServiceName, "describe_genai": described.Genai, "describe_headers": plain(described.Headers),
			"exported_span_count": len(spans.Spans),
			"observer_kind":       plain(observer.Observer.Kind), "observer_entity_types": plain(observer.Observer.EntityTypes),
			"observer_handle_matches": val(observer.Observer.Handle) == hid(exporter),
			"preset_name":             plain(preset.Preset()), "preset_endpoint": plain(preset.Endpoint()), "preset_headers": plain(presetDescribed.Headers),
		}, nil
	case "otel_exporter_telemetry":
		// Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
		// exported over HTTP to the mock collector (its requests are read through the mock's barrier).
		yes := true
		requests := lifecycleRequests(testCase)
		memorySpans := func(genai bool) (any, error) {
			opened, err := gen.OTelInterceptor{}.Create(c, gen.OtelExporterCreateRequest{
				ServiceName: ptr("conformance-otel"), TraceExportData: ptr("full"), ExportToMemory: &yes, Genai: &genai,
			})
			if err != nil {
				return nil, err
			}
			for _, request := range requests {
				if err := opened.OnLifecycle(gen.OtelExporterOnLifecycleRequest{Request: request}); err != nil {
					_ = opened.Close()
					return nil, err
				}
			}
			spans, err := opened.ExportedSpans(gen.OtelExporterSpansRequest{})
			if err != nil {
				_ = opened.Close()
				return nil, err
			}
			return plain(spans.Spans), opened.Close()
		}
		standardSpans, err := memorySpans(false)
		if err != nil {
			return nil, err
		}
		genaiSpans, err := memorySpans(true)
		if err != nil {
			return nil, err
		}
		network, err := gen.OTelInterceptor{}.Create(c, gen.OtelExporterCreateRequest{
			Endpoint: ptr(mockURL + "/traces"), Headers: map[string]string{"x-conformance-export": "kept"},
			ServiceName: ptr("conformance-otel-network"), TraceExportData: ptr("digest"),
		})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, network)
		if err := network.OnLifecycle(gen.OtelExporterOnLifecycleRequest{Request: requests[0]}); err != nil {
			return nil, err
		}
		barrier, err := (&http.Client{Timeout: 15 * time.Second}).Get(mockURL + "/__wait_for_otel")
		if err != nil {
			return nil, fmt.Errorf("otel barrier failed: %w", err)
		}
		defer barrier.Body.Close()
		var collected map[string]any
		if err := json.NewDecoder(barrier.Body).Decode(&collected); err != nil {
			return nil, fmt.Errorf("otel barrier failed: %w", err)
		}
		return map[string]any{"standard_spans": standardSpans, "genai_spans": genaiSpans, "collector_requests": collected["requests"]}, nil
	case "mcp_client_facade":
		command, err := mcpServerCommand()
		if err != nil {
			return nil, err
		}
		url := mockURL + "/mcp"
		refusals := []any{}
		for _, request := range []gen.McpTransportStartRequest{{}, {Command: command, Url: &url}} {
			opened, err := gen.McpClient{}.Create(c, request)
			if err == nil {
				_ = opened.Close()
			}
			refusals = append(refusals, errorCode(err))
		}
		timeout := 5.0
		mcp, err := gen.McpClient{}.Create(c, gen.McpTransportStartRequest{Command: command, Timeout: &timeout})
		if err != nil {
			return nil, err
		}
		tools, err := mcp.ListTools(gen.McpTransportListToolsRequest{})
		if err != nil {
			return nil, err
		}
		toolResult, err := mcp.CallTool(gen.McpTransportCallToolRequest{Name: ref("echo"), Arguments: map[string]any{"value": 3}})
		if err != nil {
			return nil, err
		}
		resources, err := mcp.ListResources(gen.McpTransportListResourcesRequest{})
		if err != nil {
			return nil, err
		}
		resource, err := mcp.ReadResource(gen.McpTransportReadResourceRequest{Uri: ref("memo://greeting")})
		if err != nil {
			return nil, err
		}
		prompts, err := mcp.ListPrompts(gen.McpTransportListPromptsRequest{})
		if err != nil {
			return nil, err
		}
		prompt, err := mcp.GetPrompt(gen.McpTransportGetPromptRequest{Name: ref("greet"), Arguments: map[string]string{"who": "ada"}})
		if err != nil {
			return nil, err
		}
		pong, err := mcp.Request(gen.McpTransportRequestRequest{Method: ref("ping")})
		if err != nil {
			return nil, err
		}
		agentTools, err := mcp.AgentTools(gen.McpTransportAgentToolsRequest{}, nil)
		if err != nil {
			return nil, err
		}
		agentToolNames := []any{}
		for _, item := range agentTools.Tools {
			agentToolNames = append(agentToolNames, item.Name)
		}
		if err := mcp.Notify(gen.McpTransportNotifyRequest{Method: ref("notifications/progress"), Params: map[string]any{"token": "facade"}}, nil); err != nil {
			return nil, err
		}
		mcpHandle := hid(mcp)
		if err := mcp.Close(); err != nil {
			return nil, err
		}
		_, closedErr := invoke(client, "mcp.transport.list_tools", map[string]any{"handle": mcpHandle})
		resourceContents := asSlice(asMap(resource.Resource)["contents"])
		promptMessages := asSlice(asMap(prompt.Prompt)["messages"])
		return map[string]any{
			"transport":              plain(mcp.Transport()),
			"tool_names":             fieldList(tools.Tools, "name"),
			"tool_result":            toolResult.Text,
			"resource_uris":          fieldList(resources.Resources, "uri"),
			"resource_text":          asMap(resourceContents[0])["text"],
			"prompt_names":           fieldList(prompts.Prompts, "name"),
			"prompt_text":            asMap(asMap(promptMessages[0])["content"])["text"],
			"request_pong":           asMap(pong.Result)["pong"] == true,
			"agent_tool_names":       agentToolNames,
			"missing_transport_code": refusals[0], "both_transports_code": refusals[1],
			"closed_rejected": closedErr != nil,
		}, nil
	case "model_providers_facade":
		// ModelProviders: per-provider constructors and resolve, all resolved and validated by Rust (model.config).
		providers := gen.NewModelProviders(c)
		out := map[string]any{}
		for _, item := range []struct {
			key   string
			build func() (gen.ModelConfigResponse, error)
		}{
			{"anthropic", func() (gen.ModelConfigResponse, error) {
				return providers.Anthropic(gen.ModelConfigRequest{Model: ref("claude-sonnet-4-5"), MaxOutputTokens: ref(int64(256))})
			}},
			{"gemini", func() (gen.ModelConfigResponse, error) {
				return providers.Gemini(gen.ModelConfigRequest{Model: ref("gemini-2.5-flash"), Temperature: ref(0.5)})
			}},
			{"openai_chat", func() (gen.ModelConfigResponse, error) {
				return providers.OpenaiChat(gen.ModelConfigRequest{Model: ref("gpt-4.1-mini"), RetryAttempts: ref(int64(2))})
			}},
			{"openai_responses", func() (gen.ModelConfigResponse, error) {
				return providers.OpenaiResponses(gen.ModelConfigRequest{Model: ref("gpt-4.1"), Store: ref(false)})
			}},
			{"openai_compatible", func() (gen.ModelConfigResponse, error) {
				return providers.OpenaiCompatible(gen.ModelConfigRequest{Model: ref("llama3"), BaseUrl: ref("http://localhost:11434/v1")})
			}},
			{"resolved_anthropic", func() (gen.ModelConfigResponse, error) {
				return providers.Resolve(gen.ModelConfigRequest{Model: ref("claude-3-5-haiku")})
			}},
			{"resolved_gemini", func() (gen.ModelConfigResponse, error) {
				return providers.Resolve(gen.ModelConfigRequest{Model: ref("gemini-2.0-flash")})
			}},
		} {
			config, err := item.build()
			if err != nil {
				return nil, err
			}
			out[item.key] = plain(config.Config)
		}
		_, missingBaseURL := providers.OpenaiCompatible(gen.ModelConfigRequest{Model: ref("llama3")})
		_, missingModel := providers.Resolve(gen.ModelConfigRequest{})
		out["missing_base_url_code"] = errorCode(missingBaseURL)
		out["missing_model_code"] = errorCode(missingModel)
		return out, nil
	case "mcp_tool_set_facade":
		command, err := mcpServerCommand()
		if err != nil {
			return nil, err
		}
		timeout := 5.0
		owned, err := gen.McpToolSet{}.Create(c, gen.McpTransportStartRequest{Command: command, Timeout: &timeout})
		if err != nil {
			return nil, err
		}
		ownedTools, err := owned.Tools(gen.McpTransportAgentToolsRequest{}, nil)
		if err != nil {
			return nil, err
		}
		if err := owned.Close(); err != nil {
			return nil, err
		}
		mcp, err := gen.McpClient{}.Create(c, gen.McpTransportStartRequest{Command: command, Timeout: &timeout})
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, mcp)
		borrowed := gen.McpToolSet{}.Borrow(c, hid(mcp))
		borrowedTools, err := borrowed.Tools(gen.McpTransportAgentToolsRequest{}, nil)
		if err != nil {
			return nil, err
		}
		if err := borrowed.Close(); err != nil {
			return nil, err
		}
		pong, err := mcp.Request(gen.McpTransportRequestRequest{Method: ref("ping")})
		if err != nil {
			return nil, err
		}
		names := func(items []gen.ToolDescriptor) []any {
			out := []any{}
			for _, item := range items {
				out = append(out, item.Name)
			}
			return out
		}
		return map[string]any{
			"owned_tool_names":                 names(ownedTools.Tools),
			"owned_required":                   asMap(ownedTools.Tools[0].Parameters)["required"],
			"borrowed_tool_names":              names(borrowedTools.Tools),
			"client_open_after_borrowed_close": asMap(pong.Result)["pong"] == true,
		}, nil
	}
	return nil, nil
}
