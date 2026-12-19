package main

// observability_mcp_cases.go runs the Metrics, OtelExporter, McpClient, MCP tool-set and model-provider cases
// through the SDK's public classes; an operation no public method exposes runs through the internal layer.

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"sort"
	"strings"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func lifecycleRequests(testCase map[string]any) []map[string]any {
	var out []map[string]any
	for _, item := range asSlice(testCase["lifecycle_requests"]) {
		out = append(out, asMap(item))
	}
	return out
}

// mcpServerCommand is the MCP fixture server's command line as the one string McpClient.Command takes (the
// environment gives it as a JSON list of words; Rust splits the string back into those words as a shell would).
func mcpServerCommand() (string, error) {
	var words []string
	if err := json.Unmarshal([]byte(os.Getenv("ISH_CONFORMANCE_MCP_SERVER_COMMAND")), &words); err != nil {
		return "", err
	}
	quoted := make([]string, 0, len(words))
	for _, word := range words {
		if word != "" && strings.IndexFunc(word, func(r rune) bool {
			return !(r == '/' || r == '.' || r == '-' || r == '_' || r == ':' || r == '=' || r == '+' || r == ',' ||
				(r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9'))
		}) < 0 {
			quoted = append(quoted, word)
			continue
		}
		quoted = append(quoted, "'"+strings.ReplaceAll(word, "'", `'\''`)+"'")
	}
	return strings.Join(quoted, " "), nil
}

func fieldList(items []any, field string) []any {
	out := []any{}
	for _, item := range items {
		out = append(out, asMap(item)[field])
	}
	return out
}

func runObservabilityMcpFacadeSection(client *IshClient, testCase map[string]any, kind, mockURL string) (_ map[string]any, closeErr error) {
	switch kind {
	case "metrics_interceptor_facade":
		metrics := &ish.Metrics{}
		metricsHandle, err := metrics.MetricsHandle()
		if err != nil {
			return nil, err
		}
		// No public method feeds a lifecycle request into Metrics: the operation runs through the internal layer.
		for _, request := range lifecycleRequests(testCase) {
			if _, err := invoke(client, "metrics.on_lifecycle", map[string]any{"handle": metricsHandle, "request": request}); err != nil {
				return nil, err
			}
		}
		if err := metrics.RecordCallWith("model", types.MetricsRecordCallRequest{DurationMs: new(2.5)}); err != nil {
			return nil, err
		}
		if err := metrics.RecordError(); err != nil {
			return nil, err
		}
		snapshot, err := metrics.Snapshot()
		if err != nil {
			return nil, err
		}
		full, calls, errorsCount, total := snapshot, snapshot.Calls, snapshot.Errors, snapshot.TotalDurationMs
		observer, err := metrics.ObserverWith(types.MetricsObserverRequest{
			Events:      []types.ObservedEvent{"after_model"},
			EntityTypes: []types.ObservedEntityType{"model"},
		})
		if err != nil {
			return nil, err
		}
		if _, err := metrics.Observer(); err != nil {
			return nil, err
		}
		// The typed observer carries no handle (the SDK sends the object's own): the answer's members, handle included,
		// are read from the operation itself.
		unfiltered, err := invoke(client, "metrics.observer", map[string]any{"handle": metricsHandle})
		if err != nil {
			return nil, err
		}
		filtered, err := invoke(client, "metrics.observer", map[string]any{"handle": metricsHandle, "events": []any{"after_model"}, "entity_types": []any{"model"}})
		if err != nil {
			return nil, err
		}
		keys := []string{}
		for key := range asMap(unfiltered["observer"]) {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		if err := metrics.Close(); err != nil {
			return nil, err
		}
		_, closedErr := invoke(client, "metrics.snapshot", map[string]any{"handle": metricsHandle})
		return map[string]any{
			"snapshot": plain(snapshot), "metrics": plain(full), "call_counts": plain(calls),
			"errors_count": errorsCount, "total_duration_ms": total,
			"observer_kind": plain(observer.Kind), "observer_events": plain(observer.Events),
			"observer_entity_types": plain(observer.EntityTypes), "observer_handle_matches": asMap(filtered["observer"])["handle"] == metricsHandle,
			"unfiltered_observer_keys": keys, "closed_rejected": closedErr != nil,
		}, nil
	case "otel_interceptor_facade":
		exporter := &ish.OtelExporter{
			ServiceName: "conformance-otel-facade", Headers: map[string]string{"x-facade": "kept"},
			TraceExportData: "full", ExportToMemory: true, Genai: true,
		}
		exporterHandle, err := exporter.OtelExporterHandle()
		if err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, exporter)
		preset := &ish.OtelExporter{Preset: "langtrace", ApiKey: "trace-token", ExportToMemory: true}
		if _, err := preset.OtelExporterHandle(); err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, preset)
		// No public method feeds a lifecycle request into the exporter: the operation runs through the internal layer.
		for _, request := range lifecycleRequests(testCase) {
			if _, err := invoke(client, "otel.exporter.on_lifecycle", map[string]any{"handle": exporterHandle, "request": request}); err != nil {
				return nil, err
			}
		}
		described, err := exporter.Describe()
		if err != nil {
			return nil, err
		}
		genai, err := exporter.GenaiEnabled()
		if err != nil {
			return nil, err
		}
		spans, err := exporter.ExportedSpans()
		if err != nil {
			return nil, err
		}
		observer, err := exporter.ObserverWith(types.OtelExporterObserverRequest{EntityTypes: []types.ObservedEntityType{"model"}})
		if err != nil {
			return nil, err
		}
		rawObserver, err := invoke(client, "otel.exporter.observer", map[string]any{"handle": exporterHandle, "entity_types": []any{"model"}})
		if err != nil {
			return nil, err
		}
		presetDescribed, err := preset.Describe()
		if err != nil {
			return nil, err
		}
		// The creator's answer is not public beyond GenaiEnabled: its other settings are read from Describe, which
		// returns the same resolved settings (Rust's defaults and the preset applied).
		return map[string]any{
			"endpoint": described.Endpoint, "service_name": described.ServiceName, "trace_export_data": described.TraceExportData,
			"export_to_memory": described.ExportToMemory, "disabled": described.Disabled, "genai": genai,
			"preset": optionalText(deref(described.Preset)), "headers": plain(described.Headers),
			"describe_service_name": described.ServiceName, "describe_genai": described.Genai, "describe_headers": plain(described.Headers),
			"exported_span_count": len(spans.Spans),
			"observer_kind":       plain(observer.Kind), "observer_entity_types": plain(observer.EntityTypes),
			"observer_handle_matches": asMap(rawObserver["observer"])["handle"] == exporterHandle,
			"preset_name":             plain(presetDescribed.Preset), "preset_endpoint": presetDescribed.Endpoint, "preset_headers": plain(presetDescribed.Headers),
		}, nil
	case "otel_exporter_telemetry":
		// Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
		// exported over HTTP to the mock collector (its requests are read through the mock's barrier).
		requests := lifecycleRequests(testCase)
		onLifecycle := func(exporter *ish.OtelExporter, request map[string]any) error {
			handle, err := exporter.OtelExporterHandle()
			if err != nil {
				return err
			}
			_, err = invoke(client, "otel.exporter.on_lifecycle", map[string]any{"handle": handle, "request": request})
			return err
		}
		memorySpans := func(genai bool) (any, error) {
			opened := &ish.OtelExporter{ServiceName: "conformance-otel", TraceExportData: "full", ExportToMemory: true, Genai: genai}
			if _, err := opened.OtelExporterHandle(); err != nil {
				return nil, err
			}
			for _, request := range requests {
				if err := onLifecycle(opened, request); err != nil {
					_ = opened.Close()
					return nil, err
				}
			}
			spans, err := opened.ExportedSpans()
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
		network := &ish.OtelExporter{
			Endpoint: mockURL + "/traces", Headers: map[string]string{"x-conformance-export": "kept"},
			ServiceName: "conformance-otel-network", TraceExportData: "digest",
		}
		if _, err := network.OtelExporterHandle(); err != nil {
			return nil, err
		}
		defer closeInto(&closeErr, network)
		if err := onLifecycle(network, requests[0]); err != nil {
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
		for _, opened := range []*ish.McpClient{{}, {Command: new(command), URL: new(url)}} {
			_, err := opened.McpClientHandle()
			if err == nil {
				_ = opened.Close()
			}
			refusals = append(refusals, errorCode(err))
		}
		mcp := &ish.McpClient{Command: new(command), Timeout: new(5.0)}
		mcpHandle, err := mcp.McpClientHandle()
		if err != nil {
			return nil, err
		}
		tools, err := mcp.Tools()
		if err != nil {
			return nil, err
		}
		toolResult, err := mcp.CallToolWith("echo", types.McpTransportCallToolRequest{Arguments: new(any(map[string]any{"value": 3}))})
		if err != nil {
			return nil, err
		}
		resources, err := mcp.Resources()
		if err != nil {
			return nil, err
		}
		resource, err := mcp.ReadResource("memo://greeting")
		if err != nil {
			return nil, err
		}
		prompts, err := mcp.Prompts()
		if err != nil {
			return nil, err
		}
		prompt, err := mcp.PromptWith("greet", types.McpTransportGetPromptRequest{Arguments: map[string]string{"who": "ada"}})
		if err != nil {
			return nil, err
		}
		pong, err := mcp.Request("ping")
		if err != nil {
			return nil, err
		}
		// The agent-tool descriptors of a client are not a public method (an Agent takes the client in McpClients):
		// the operation runs through the internal layer.
		agentTools, err := callOn[types.McpTransportAgentToolsResponse]("mcp.transport.agent_tools", mcpHandle, types.McpTransportAgentToolsRequest{})
		if err != nil {
			return nil, err
		}
		agentToolNames := []any{}
		for _, item := range agentTools.Tools {
			agentToolNames = append(agentToolNames, item.Name)
		}
		if err := mcp.NotifyWith("notifications/progress", types.McpTransportNotifyRequest{Params: new(any(map[string]any{"token": "facade"}))}); err != nil {
			return nil, err
		}
		transport, err := mcp.Transport()
		if err != nil {
			return nil, err
		}
		if err := mcp.Close(); err != nil {
			return nil, err
		}
		_, closedErr := invoke(client, "mcp.transport.list_tools", map[string]any{"handle": mcpHandle})
		resourceContents := asSlice(asMap(plain(resource))["contents"])
		promptMessages := asSlice(asMap(plain(prompt))["messages"])
		return map[string]any{
			"transport":              plain(transport),
			"tool_names":             fieldList(asSlice(plain(tools)), "name"),
			"tool_result":            toolResult,
			"resource_uris":          fieldList(asSlice(plain(resources)), "uri"),
			"resource_text":          asMap(resourceContents[0])["text"],
			"prompt_names":           fieldList(asSlice(plain(prompts)), "name"),
			"prompt_text":            asMap(asMap(promptMessages[0])["content"])["text"],
			"request_pong":           asMap(plain(pong))["pong"] == true,
			"agent_tool_names":       agentToolNames,
			"missing_transport_code": refusals[0], "both_transports_code": refusals[1],
			"closed_rejected": closedErr != nil,
		}, nil
	case "model_providers_facade":
		// Per-provider configs and resolve, all resolved and validated by Rust (model.config). No public class
		// exposes model.config, so it runs through the internal layer with the same requests.
		config := func(request types.ModelConfigRequest) (types.ModelConfigResponse, error) {
			return core.Call[types.ModelConfigResponse]("model.config", request)
		}
		out := map[string]any{}
		for _, item := range []struct {
			key     string
			request types.ModelConfigRequest
		}{
			{"anthropic", types.ModelConfigRequest{Provider: new(types.ModelProviderKind("anthropic")), Model: new("claude-sonnet-4-5"), MaxOutputTokens: ref(256)}},
			{"gemini", types.ModelConfigRequest{Provider: new(types.ModelProviderKind("gemini")), Model: new("gemini-2.5-flash"), Temperature: ref(0.5)}},
			{"openai_chat", types.ModelConfigRequest{Provider: new(types.ModelProviderKind("openai_chat")), Model: new("gpt-4.1-mini"), RetryAttempts: ref(2)}},
			{"openai_responses", types.ModelConfigRequest{Provider: new(types.ModelProviderKind("openai_responses")), Model: new("gpt-4.1"), Store: new(false)}},
			{"openai_compatible", types.ModelConfigRequest{Provider: new(types.ModelProviderKind("openai_compatible")), Model: new("llama3"), BaseURL: "http://localhost:11434/v1"}},
			{"resolved_anthropic", types.ModelConfigRequest{Model: new("claude-3-5-haiku")}},
			{"resolved_gemini", types.ModelConfigRequest{Model: new("gemini-2.0-flash")}},
		} {
			resolved, err := config(item.request)
			if err != nil {
				return nil, err
			}
			out[item.key] = plain(resolved.Config)
		}
		_, missingBaseURL := config(types.ModelConfigRequest{Provider: new(types.ModelProviderKind("openai_compatible")), Model: new("llama3")})
		_, missingModel := config(types.ModelConfigRequest{})
		out["missing_base_url_code"] = errorCode(missingBaseURL)
		out["missing_model_code"] = errorCode(missingModel)
		return out, nil
	case "mcp_tool_set_facade":
		// The 0.2.0 SDK has no McpToolSet: an Agent takes McpClients and Rust reads their agent tools
		// (mcp.transport.agent_tools, internal). Owned: the tools of a client the case opens and closes; borrowed: the
		// tools of a client that stays open, and the client still answers afterwards.
		command, err := mcpServerCommand()
		if err != nil {
			return nil, err
		}
		agentTools := func(mcp *ish.McpClient) ([]types.OperationToolDescriptor, error) {
			handle, err := mcp.McpClientHandle()
			if err != nil {
				return nil, err
			}
			response, err := callOn[types.McpTransportAgentToolsResponse]("mcp.transport.agent_tools", handle, types.McpTransportAgentToolsRequest{})
			return response.Tools, err
		}
		owned := &ish.McpClient{Command: new(command), Timeout: new(5.0)}
		ownedTools, err := agentTools(owned)
		if err != nil {
			_ = owned.Close()
			return nil, err
		}
		if err := owned.Close(); err != nil {
			return nil, err
		}
		mcp := &ish.McpClient{Command: new(command), Timeout: new(5.0)}
		defer closeInto(&closeErr, mcp)
		borrowedTools, err := agentTools(mcp)
		if err != nil {
			return nil, err
		}
		pong, err := mcp.Request("ping")
		if err != nil {
			return nil, err
		}
		names := func(items []types.OperationToolDescriptor) []any {
			out := []any{}
			for _, item := range items {
				out = append(out, item.Name)
			}
			return out
		}
		return map[string]any{
			"owned_tool_names":                  names(ownedTools),
			"owned_required":                    asMap(plain(ownedTools[0].Schema))["required"], // the descriptor's JSON Schema is its schema
			"borrowed_tool_names":               names(borrowedTools),
			"owner_usable_after_borrowed_close": asMap(plain(pong))["pong"] == true,
		}, nil
	}
	return nil, nil
}

// optionalText is an optional text member as JSON: null when it is unset (the empty string).
func optionalText(text string) any {
	if text == "" {
		return nil
	}
	return text
}
