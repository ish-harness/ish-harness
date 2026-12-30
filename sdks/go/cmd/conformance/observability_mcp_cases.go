package main

// observability_mcp_cases.go runs the Metrics, OtelExporter, McpClient, MCP tool-set and model-provider cases
// as the Rust runner does: through the raw operations.

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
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
			return !(r == '/' || r == '.' || r == '-' || r == '_' || r == ':' || r == '=' || r == '+' || r == ',' || r == '@' || r == '%' ||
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
		// Rust drives this case through the raw operations (metrics.*): so does Go.
		created, err := invoke(client, "metrics.create", nil)
		if err != nil {
			return nil, err
		}
		metricsHandle := rawHandle(created)
		for _, request := range lifecycleRequests(testCase) {
			if _, err := invoke(client, "metrics.on_lifecycle", map[string]any{"handle": metricsHandle, "request": request}); err != nil {
				return nil, err
			}
		}
		if _, err := invoke(client, "metrics.record_call", map[string]any{"handle": metricsHandle, "entity_type": "model", "duration_ms": 2.5}); err != nil {
			return nil, err
		}
		if _, err := invoke(client, "metrics.record_error", map[string]any{"handle": metricsHandle}); err != nil {
			return nil, err
		}
		snapshot, err := invoke(client, "metrics.snapshot", map[string]any{"handle": metricsHandle})
		if err != nil {
			return nil, err
		}
		filtered, err := invoke(client, "metrics.observer", map[string]any{"handle": metricsHandle, "events": []any{"after_model"}, "entity_types": []any{"model"}})
		if err != nil {
			return nil, err
		}
		observer := asMap(filtered["observer"])
		unfiltered, err := invoke(client, "metrics.observer", map[string]any{"handle": metricsHandle})
		if err != nil {
			return nil, err
		}
		keys := []string{}
		for key := range asMap(unfiltered["observer"]) {
			keys = append(keys, key)
		}
		sort.Strings(keys)
		if _, err := invoke(client, "handle.close", map[string]any{"handle": metricsHandle}); err != nil {
			return nil, err
		}
		_, closedErr := invoke(client, "metrics.snapshot", map[string]any{"handle": metricsHandle})
		return map[string]any{
			"snapshot": snapshot, "metrics": snapshot, "call_counts": snapshot["calls"],
			"errors_count": snapshot["errors"], "total_duration_ms": snapshot["total_duration_ms"],
			"observer_kind": observer["kind"], "observer_events": observer["events"],
			"observer_entity_types": observer["entity_types"], "observer_handle_matches": observer["handle"] == metricsHandle,
			"unfiltered_observer_keys": keys, "closed_rejected": closedErr != nil,
		}, nil
	case "otel_interceptor_facade":
		// Rust drives this case through the raw operations (otel.exporter.*): so does Go.
		created, err := invoke(client, "otel.exporter.create", map[string]any{
			"service_name": "conformance-otel-facade", "headers": map[string]any{"x-facade": "kept"},
			"trace_export_data": "full", "export_to_memory": true, "genai": true,
		})
		if err != nil {
			return nil, err
		}
		preset, err := invoke(client, "otel.exporter.create", map[string]any{"preset": "langtrace", "api_key": "trace-token", "export_to_memory": true})
		if err != nil {
			return nil, err
		}
		exporterHandle := rawHandle(created)
		for _, request := range lifecycleRequests(testCase) {
			if _, err := invoke(client, "otel.exporter.on_lifecycle", map[string]any{"handle": exporterHandle, "request": request}); err != nil {
				return nil, err
			}
		}
		described, err := invoke(client, "otel.exporter.describe", map[string]any{"handle": exporterHandle})
		if err != nil {
			return nil, err
		}
		spansAnswer, err := invoke(client, "otel.exporter.spans", map[string]any{"handle": exporterHandle})
		if err != nil {
			return nil, err
		}
		observerAnswer, err := invoke(client, "otel.exporter.observer", map[string]any{"handle": exporterHandle, "entity_types": []any{"model"}})
		if err != nil {
			return nil, err
		}
		observer := asMap(observerAnswer["observer"])
		presetDescribed, err := invoke(client, "otel.exporter.describe", map[string]any{"handle": preset["handle"]})
		if err != nil {
			return nil, err
		}
		for _, opened := range []map[string]any{created, preset} {
			if _, err := invoke(client, "handle.close", map[string]any{"handle": opened["handle"]}); err != nil {
				return nil, err
			}
		}
		return map[string]any{
			"endpoint": created["endpoint"], "service_name": created["service_name"],
			"trace_export_data": created["trace_export_data"], "export_to_memory": created["export_to_memory"],
			"disabled": created["disabled"], "genai": created["genai"], "preset": created["preset"],
			"headers":               described["headers"],
			"describe_service_name": described["service_name"], "describe_genai": described["genai"],
			"describe_headers":    described["headers"],
			"exported_span_count": len(asSlice(spansAnswer["spans"])),
			"observer_kind":       observer["kind"], "observer_entity_types": observer["entity_types"],
			"observer_handle_matches": observer["handle"] == exporterHandle,
			"preset_name":             preset["preset"], "preset_endpoint": preset["endpoint"], "preset_headers": presetDescribed["headers"],
		}, nil
	case "otel_exporter_memory_limit":
		// More tool spans than an exporter keeps in memory: the oldest are dropped and counted.
		opened, err := invoke(client, "otel.exporter.create", map[string]any{"service_name": "conformance-otel-limit", "export_to_memory": true})
		if err != nil {
			return nil, err
		}
		count, err := strconv.Atoi(fmt.Sprint(testCase["span_count"]))
		if err != nil {
			return nil, err
		}
		for number := 0; number < count; number++ {
			context := map[string]any{"trace_id": "0123456789abcdef0123456789abcdef", "span_id": "0123456789abcdef",
				"entity_type": "tool", "entity_name": fmt.Sprintf("tool-%d", number), "duration_ms": 1}
			if _, err := invoke(client, "otel.exporter.on_lifecycle", map[string]any{"handle": opened["handle"],
				"request": map[string]any{"event": "after_tool", "context": context}}); err != nil {
				return nil, err
			}
		}
		answer, err := invoke(client, "otel.exporter.spans", map[string]any{"handle": opened["handle"]})
		if err != nil {
			return nil, err
		}
		if _, err := invoke(client, "handle.close", map[string]any{"handle": opened["handle"]}); err != nil {
			return nil, err
		}
		spans := asSlice(answer["spans"])
		first, _ := spans[0].(map[string]any)
		last, _ := spans[len(spans)-1].(map[string]any)
		return map[string]any{"kept": len(spans), "dropped": answer["dropped"], "first_name": first["name"], "last_name": last["name"]}, nil
	case "otel_exporter_telemetry":
		// Model and tool success/error spans, in the standard and the GenAI convention, kept in memory; and one span
		// exported over HTTP to the mock collector (its requests are read through the mock's barrier). Rust drives this
		// case through the raw operations (otel.exporter.*): so does Go.
		requests := lifecycleRequests(testCase)
		memorySpans := func(genai bool) (any, error) {
			create := map[string]any{"service_name": "conformance-otel", "trace_export_data": "full", "export_to_memory": true}
			if genai { // false is the unset value of the member, as in the other runners
				create["genai"] = true
			}
			opened, err := invoke(client, "otel.exporter.create", create)
			if err != nil {
				return nil, err
			}
			for _, request := range requests {
				if _, err := invoke(client, "otel.exporter.on_lifecycle", map[string]any{"handle": opened["handle"], "request": request}); err != nil {
					return nil, err
				}
			}
			spans, err := invoke(client, "otel.exporter.spans", map[string]any{"handle": opened["handle"]})
			if err != nil {
				return nil, err
			}
			if _, err := invoke(client, "handle.close", map[string]any{"handle": opened["handle"]}); err != nil {
				return nil, err
			}
			return spans["spans"], nil
		}
		standardSpans, err := memorySpans(false)
		if err != nil {
			return nil, err
		}
		genaiSpans, err := memorySpans(true)
		if err != nil {
			return nil, err
		}
		network, err := invoke(client, "otel.exporter.create", map[string]any{
			"endpoint": mockURL + "/traces", "headers": map[string]any{"x-conformance-export": "kept"},
			"service_name": "conformance-otel-network", "trace_export_data": "digest",
		})
		if err != nil {
			return nil, err
		}
		if _, err := invoke(client, "otel.exporter.on_lifecycle", map[string]any{"handle": network["handle"], "request": requests[0]}); err != nil {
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
		if _, err := invoke(client, "handle.close", map[string]any{"handle": network["handle"]}); err != nil {
			return nil, err
		}
		return map[string]any{"standard_spans": standardSpans, "genai_spans": genaiSpans, "collector_requests": collected["requests"]}, nil
	case "mcp_client_facade":
		// Rust drives this case through the raw operations (mcp.transport.*): so does Go.
		command, err := mcpServerCommand()
		if err != nil {
			return nil, err
		}
		url := mockURL + "/mcp"
		refusal := func(request map[string]any) any {
			started, err := invoke(client, "mcp.transport.start", request)
			if err != nil {
				return errorCode(err)
			}
			_, _ = invoke(client, "mcp.transport.close", map[string]any{"handle": started["handle"]})
			return nil
		}
		missing := refusal(map[string]any{})
		both := refusal(map[string]any{"command": command, "url": url})
		started, err := invoke(client, "mcp.transport.start", map[string]any{"command": command, "timeout": 5})
		if err != nil {
			return nil, err
		}
		mcpHandle := rawHandle(started)
		call := func(op string, extra map[string]any) (map[string]any, error) {
			extra["handle"] = mcpHandle
			return invoke(client, op, extra)
		}
		prompt, err := call("mcp.transport.get_prompt", map[string]any{"name": "greet", "arguments": map[string]any{"who": "ada"}})
		if err != nil {
			return nil, err
		}
		tools, err := call("mcp.transport.list_tools", map[string]any{})
		if err != nil {
			return nil, err
		}
		toolResult, err := call("mcp.transport.call_tool", map[string]any{"name": "echo", "arguments": map[string]any{"value": 3}})
		if err != nil {
			return nil, err
		}
		resources, err := call("mcp.transport.list_resources", map[string]any{})
		if err != nil {
			return nil, err
		}
		resource, err := call("mcp.transport.read_resource", map[string]any{"uri": "memo://greeting"})
		if err != nil {
			return nil, err
		}
		prompts, err := call("mcp.transport.list_prompts", map[string]any{})
		if err != nil {
			return nil, err
		}
		pong, err := call("mcp.transport.request", map[string]any{"method": "ping"})
		if err != nil {
			return nil, err
		}
		agentTools, err := call("mcp.transport.agent_tools", map[string]any{})
		if err != nil {
			return nil, err
		}
		resourceContents := asSlice(asMap(resource["resource"])["contents"])
		promptMessages := asSlice(asMap(prompt["prompt"])["messages"])
		results := map[string]any{
			"transport":              started["transport"],
			"tool_names":             fieldList(asSlice(tools["tools"]), "name"),
			"tool_result":            toolResult["text"],
			"resource_uris":          fieldList(asSlice(resources["resources"]), "uri"),
			"resource_text":          asMap(resourceContents[0])["text"],
			"prompt_names":           fieldList(asSlice(prompts["prompts"]), "name"),
			"prompt_text":            asMap(asMap(promptMessages[0])["content"])["text"],
			"request_pong":           asMap(pong["result"])["pong"] == true,
			"agent_tool_names":       fieldList(asSlice(agentTools["tools"]), "name"),
			"missing_transport_code": missing, "both_transports_code": both,
		}
		if _, err := call("mcp.transport.notify", map[string]any{"method": "notifications/progress", "params": map[string]any{"token": "facade"}}); err != nil {
			return nil, err
		}
		if _, err := invoke(client, "mcp.transport.close", map[string]any{"handle": mcpHandle}); err != nil {
			return nil, err
		}
		_, closedErr := call("mcp.transport.list_tools", map[string]any{})
		results["closed_rejected"] = closedErr != nil
		return results, nil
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
			{"openai_compatible", types.ModelConfigRequest{Provider: new(types.ModelProviderKind("openai_compatible")), Model: new("llama3"), BaseURL: new("http://localhost:11434/v1")}},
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
		// Rust drives this case through the raw operations (mcp.transport.*): so does Go. Owned: the tools of a client
		// the case opens and closes; borrowed: the tools of a client that stays open, and the client still answers afterwards.
		command, err := mcpServerCommand()
		if err != nil {
			return nil, err
		}
		start := func() (string, error) {
			started, err := invoke(client, "mcp.transport.start", map[string]any{"command": command, "timeout": 5})
			return rawHandle(started), err
		}
		owned, err := start()
		if err != nil {
			return nil, err
		}
		ownedTools, err := invoke(client, "mcp.transport.agent_tools", map[string]any{"handle": owned})
		if err != nil {
			return nil, err
		}
		if _, err := invoke(client, "mcp.transport.close", map[string]any{"handle": owned}); err != nil {
			return nil, err
		}
		mcpHandle, err := start()
		if err != nil {
			return nil, err
		}
		borrowedTools, err := invoke(client, "mcp.transport.agent_tools", map[string]any{"handle": mcpHandle})
		if err != nil {
			return nil, err
		}
		pong, err := invoke(client, "mcp.transport.request", map[string]any{"handle": mcpHandle, "method": "ping"})
		if err != nil {
			return nil, err
		}
		if _, err := invoke(client, "mcp.transport.close", map[string]any{"handle": mcpHandle}); err != nil {
			return nil, err
		}
		return map[string]any{
			"owned_tool_names":                  fieldList(asSlice(ownedTools["tools"]), "name"),
			"owned_required":                    asMap(asMap(asSlice(ownedTools["tools"])[0])["schema"])["required"],
			"borrowed_tool_names":               fieldList(asSlice(borrowedTools["tools"]), "name"),
			"owner_usable_after_borrowed_close": asMap(pong["result"])["pong"] == true,
		}, nil
	}
	return nil, nil
}

// rawHandle is the handle id of an operation's answer.
func rawHandle(answer map[string]any) string {
	text, _ := answer["handle"].(string)
	return text
}

// optionalText is an optional text member as JSON: null when it is unset (the empty string).
func optionalText(text string) any {
	if text == "" {
		return nil
	}
	return text
}
