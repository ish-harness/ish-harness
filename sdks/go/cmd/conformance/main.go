package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"math/big"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func invoke(client *IshClient, op string, payload map[string]any) (map[string]any, error) {
	return invokeStep(client, op, payload, false)
}

// invokeStep is invoke for an operation step of a case: `refused` says that the step wants an error.
func invokeStep(client *IshClient, op string, payload map[string]any, refused bool) (map[string]any, error) {
	if payload == nil {
		payload = map[string]any{}
	}
	if op == "mcp.transport.close" || op == "events.durable_mailbox.close" {
		op = "handle.close" // the close of a handle is the one operation of every class
	}
	return client.invoke(op, payload, refused)
}

// setMembers is the named members of an answer that are set: an unset member is absent, as in every SDK.
func setMembers(answer map[string]any, names ...string) map[string]any {
	out := map[string]any{}
	for _, name := range names {
		if value := answer[name]; value != nil {
			out[name] = value
		}
	}
	return out
}

func encodeJSON(v any) (string, error) {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(v); err != nil {
		return "", err
	}
	return strings.TrimSuffix(buf.String(), "\n"), nil
}

// jsonBytes is a byte list given in a case (a JSON array of numbers) as the bytes it holds (bytes are base64 text on the wire).
func jsonBytes(value any) []byte {
	items := asSlice(value)
	out := make([]byte, 0, len(items))
	for _, item := range items {
		if n, ok := asInt64(item); ok {
			out = append(out, byte(n))
		}
	}
	return out
}

func decodeJSON(raw string, target any) error {
	dec := json.NewDecoder(strings.NewReader(raw))
	dec.UseNumber()
	return dec.Decode(target)
}

// joinedText is the texts of a list, one after the other.
func joinedText(parts []any) string {
	var text strings.Builder
	for _, part := range parts {
		text.WriteString(asString(part))
	}
	return text.String()
}

func canonicalJSONString(v any) string {
	s, err := encodeJSON(v)
	if err != nil {
		return ""
	}
	return s
}

func cloneMap(src map[string]any) map[string]any {
	if src == nil {
		return map[string]any{}
	}
	out := make(map[string]any, len(src))
	for k, v := range src {
		out[k] = cloneValue(v)
	}
	return out
}

func cloneValue(v any) any {
	switch tv := v.(type) {
	case map[string]any:
		return cloneMap(tv)
	case []any:
		out := make([]any, len(tv))
		for i, item := range tv {
			out[i] = cloneValue(item)
		}
		return out
	default:
		return v
	}
}

func asMap(v any) map[string]any {
	if m, ok := v.(map[string]any); ok {
		return m
	}
	return nil
}

func asSlice(v any) []any {
	if s, ok := v.([]any); ok {
		return s
	}
	return []any{}
}

func asString(v any) string {
	if s, ok := v.(string); ok {
		return s
	}
	return ""
}

func asBool(v any) (bool, bool) {
	b, ok := v.(bool)
	return b, ok
}

func asInt64(v any) (int64, bool) {
	switch tv := v.(type) {
	case json.Number:
		if i, err := tv.Int64(); err == nil {
			return i, true
		}
		if f, err := tv.Float64(); err == nil {
			return int64(f), true
		}
		return 0, false
	case int:
		return int64(tv), true
	case int64:
		return tv, true
	case uint64:
		return int64(tv), true
	case float64:
		return int64(tv), true
	default:
		return 0, false
	}
}

func asFloat64(v any) (float64, bool) {
	switch tv := v.(type) {
	case json.Number:
		f, err := tv.Float64()
		return f, err == nil
	case float64:
		return tv, true
	case int:
		return float64(tv), true
	case int64:
		return float64(tv), true
	case uint64:
		return float64(tv), true
	default:
		return 0, false
	}
}

func nowSecs() float64 {
	return float64(time.Now().UnixNano()) / 1e9
}

func nowNs() uint64 {
	return uint64(time.Now().UnixNano())
}

func uniqueTempDir(prefix string) (string, error) {
	return os.MkdirTemp("", prefix)
}

func formatElapsedOneDecimal(startedAt float64, completedAt float64) string {
	elapsed := math.Round((completedAt-startedAt)*10.0) / 10.0
	if elapsed == 0 {
		elapsed = 0
	}
	return strconv.FormatFloat(elapsed, 'f', -1, 64)
}

type agentCallbackState struct {
	client                *IshClient
	kind                  string
	toolFlags             map[string]any
	mu                    sync.Mutex
	events                []string
	toolArguments         []any
	toolMetadataActive    int
	toolMetadataMaxActive int
	toolMetadataArguments []string
	toolError             error
	hostModelRequests     []map[string]any
	hostSubagents         []AgentSubagent
	subagentDefinitions   []types.SubagentDefinition
	hostSubagentResults   map[string]any
	streamSummary         []any
	streamedContent       *string
	streamMetrics         map[string]any
}

// configureHostSubagents installs the public-API host subagents for the Rust-owned dispatch cases.
// The SDK sends descriptors only; Rust normalises, routes, and guards the invocation.
func (s *agentCallbackState) configureHostSubagents(kind string, client *IshClient, model any) {
	switch kind {
	case "host_subagent_normalized_arguments":
		s.hostSubagents = []AgentSubagent{{
			Name: "reviewer", Description: "Review source evidence", ReturnDirect: ref(true),
			HostExecute: func(_ context.Context, args map[string]any) (any, error) {
				delegation := asMap(args["delegation"])
				depth, _ := asInt64(delegation["depth"])
				s.mu.Lock()
				defer s.mu.Unlock()
				s.toolArguments = append(s.toolArguments, asString(args["prompt"]))
				s.hostSubagentResults = map[string]any{
					"subagent_name": args["subagent_name"], "prompt": args["prompt"], "context": args["context"],
					"delegation_depth": depth, "delegation_chain": delegation["chain"],
				}
				return "host-child-result", nil
			},
		}}
	case "host_subagent_unknown_name":
		s.hostSubagentResults = map[string]any{"host_invocations": 0}
		s.hostSubagents = []AgentSubagent{{
			Name: "reviewer", Description: "Review source evidence", ReturnDirect: ref(false),
			HostExecute: func(context.Context, map[string]any) (any, error) {
				s.mu.Lock()
				defer s.mu.Unlock()
				s.hostSubagentResults["host_invocations"] = s.hostSubagentResults["host_invocations"].(int) + 1
				return "host-child-result", nil
			},
		}}
	case "host_subagent_nested_depth":
		s.hostSubagentResults = map[string]any{"outer_invocations": 0}
		s.hostSubagents = []AgentSubagent{{
			Name: "reviewer", Description: "Review source evidence", ReturnDirect: ref(false),
			HostExecute: func(ctx context.Context, args map[string]any) (any, error) {
				s.mu.Lock()
				s.hostSubagentResults["outer_invocations"] = s.hostSubagentResults["outer_invocations"].(int) + 1
				s.mu.Unlock()
				// The nested run forwards the invocation's delegation through ctx; Rust refuses it.
				_, err := client.Run(ctx, AgentRunRequest{
					AgentName: "reviewer",
					AdditionalProperties: map[string]any{
						"model": model, "instructions": "Follow the user instruction exactly.", "user_prompt": "nested",
						"delegation": args["delegation"],
					},
				})
				s.mu.Lock()
				defer s.mu.Unlock()
				if err != nil {
					s.hostSubagentResults["nested_error"] = err.Error()
					s.hostSubagentResults["nested_error_code"] = errorCode(err)
				}
				return "nested run refused", nil
			},
		}}
	}
}

func newAgentCallbackState(client *IshClient, kind string, toolFlags map[string]any) *agentCallbackState {
	if toolFlags == nil {
		toolFlags = map[string]any{}
	}
	return &agentCallbackState{
		client:                client,
		kind:                  kind,
		toolFlags:             toolFlags,
		events:                []string{},
		toolArguments:         []any{},
		toolMetadataArguments: []string{},
		hostModelRequests:     []map[string]any{},
		streamSummary:         []any{},
	}
}

var doneEventKeys = []string{
	"content",
	"prompt_tokens",
	"completion_tokens",
	"reasoning_tokens",
	"total_tokens",
	"total_cost_usd",
	"cost_is_estimate",
	"cost_estimate_complete",
	"tool_calls_count",
	"data",
	"model_usages",
	"verification",
}

func (s *agentCallbackState) onStreamEvent(event map[string]any) {
	eventType := asString(event["event_type"])
	rawData := event["data"]
	var data any = rawData
	s.mu.Lock()
	defer s.mu.Unlock()
	if eventType == "done" {
		if obj := asMap(rawData); obj != nil {
			filtered := make(map[string]any, len(doneEventKeys))
			for _, k := range doneEventKeys {
				if val, exists := obj[k]; exists {
					filtered[k] = val
				} else {
					filtered[k] = nil
				}
			}
			if content, ok := obj["content"].(string); ok {
				cp := content
				s.streamedContent = &cp
			}
			s.streamMetrics = obj
			data = filtered
		}
	}
	s.streamSummary = append(s.streamSummary, map[string]any{
		"event_type": eventType,
		"data":       data,
	})
}

func (s *agentCallbackState) onPolicyDecision(req map[string]any) (any, error) {
	if asString(req["action"]) == "sanitize" {
		payload := asString(req["payload"])
		sanitized := strings.ReplaceAll(payload, "ticket=ISH-7731", "ticket=[KEPT_ENGINE]")
		return map[string]any{"allowed": true, "sanitized_payload": sanitized}, nil
	}
	return map[string]any{"allowed": true}, nil
}

func (s *agentCallbackState) onLifecycle(_ context.Context, req map[string]any) (any, bool, error) {
	event := asString(req["event"])
	s.mu.Lock()
	s.events = append(s.events, event)
	s.mu.Unlock()

	ctxMap := cloneMap(asMap(req["context"]))
	if s.kind == "model_lifecycle" && event == "before_model" && req["chunk"] == nil {
		if arr, ok := ctxMap["input_payload"].([]any); ok {
			arr = append(arr, map[string]any{"role": "system", "content": []any{map[string]any{"type": "text", "text": "conformance-before-model"}}})
			ctxMap["input_payload"] = arr
		}
		return ctxMap, true, nil
	}
	if s.kind == "model_lifecycle" && event == "after_model" {
		if obj := asMap(ctxMap["output_payload"]); obj != nil {
			obj["content"] = "conformance-after-model"
			ctxMap["output_payload"] = obj
		}
		return ctxMap, true, nil
	}
	if s.kind == "tool_lifecycle" && event == "before_tool" {
		if obj := asMap(ctxMap["input_payload"]); obj != nil {
			obj["value"] = "conformance-mutated"
			ctxMap["input_payload"] = obj
		}
		return ctxMap, true, nil
	}
	if s.kind == "tool_lifecycle" && event == "after_tool" {
		ctxMap["output_payload"] = "conformance-after-tool"
		return ctxMap, true, nil
	}
	if s.kind == "before_model_failure" && event == "before_model" {
		return nil, false, errors.New("conformance lifecycle failure")
	}
	return nil, false, nil
}

func (s *agentCallbackState) onModelCall(_ context.Context, req map[string]any) (map[string]any, error) {
	s.mu.Lock()
	s.hostModelRequests = append(s.hostModelRequests, req)
	callIndex := len(s.hostModelRequests)
	s.mu.Unlock()
	if callIndex == 1 {
		return map[string]any{
			"content": nil,
			"tool_calls": []any{
				map[string]any{
					"id":        "host-call-1",
					"name":      "lookup",
					"arguments": map[string]any{"key": "parity"},
				},
			},
			"prompt_tokens":     2,
			"completion_tokens": 1,
		}, nil
	}
	return map[string]any{
		"content":           `{"answer":"host provider worked"}`,
		"tool_calls":        []any{},
		"prompt_tokens":     3,
		"completion_tokens": 2,
	}, nil
}

func (s *agentCallbackState) onToolCall(_ context.Context, name string, args map[string]any) (any, error) {
	switch name {
	case "review_document":
		cid := asString(args["case_id"])
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, cid)
		s.mu.Unlock()
		return "bundle-tool-result", nil
	case "lookup":
		key := asString(args["key"])
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, key)
		s.mu.Unlock()
		return "value:" + key, nil
	case "read_metrics":
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, "read_metrics")
		s.mu.Unlock()
		return "CPU: 42%", nil
	case "write_metrics":
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, "write_metrics")
		s.mu.Unlock()
		return "written", nil
	case "metadata_a", "metadata_b":
		val := asString(args["value"])
		s.mu.Lock()
		s.toolMetadataActive++
		if s.toolMetadataActive > s.toolMetadataMaxActive {
			s.toolMetadataMaxActive = s.toolMetadataActive
		}
		s.toolMetadataArguments = append(s.toolMetadataArguments, val)
		s.mu.Unlock()

		time.Sleep(100 * time.Millisecond)

		s.mu.Lock()
		if s.toolMetadataActive > 0 {
			s.toolMetadataActive--
		}
		s.mu.Unlock()
		return "metadata:" + val, nil
	case "flaky_query":
		q := asString(args["query"])
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, q)
		s.mu.Unlock()
		return "Not found", nil
	case "zip_pairs", "cartesian_pairs", "invalid_pairs":
		left := asString(args["left"])
		right := asString(args["right"])
		pair := left + "/" + right
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, pair)
		s.mu.Unlock()
		return "pair:" + pair, nil
	case "failing_lookup":
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, asString(args["value"]))
		s.toolError = errors.New("conformance tool failure")
		s.mu.Unlock()
		return nil, s.toolError
	case "batch_lookup":
		items := asString(args["items"])
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, items)
		s.mu.Unlock()
		return "lookup:" + items, nil
	case "task":
		if s.kind == "host_subagent_callback" {
			norm, err := invoke(s.client, "subagent.task.normalize", map[string]any{"arguments": args})
			if err != nil {
				return nil, err
			}
			sname := asString(norm["subagent_name"])
			prompt := asString(norm["prompt"])
			if sname != "reviewer" {
				return fmt.Sprintf("Error: Unknown subagent '%s'. Available: reviewer", sname), nil
			}
			s.mu.Lock()
			s.toolArguments = append(s.toolArguments, prompt)
			s.mu.Unlock()
			return "host-child-result", nil
		}
		return nil, fmt.Errorf("Unknown host tool '%s'", name)
	case "echo":
		if s.kind == "tool_number_kinds" {
			s.mu.Lock()
			s.toolArguments = append(s.toolArguments, numberKinds(args))
			s.mu.Unlock()
			return "numbers observed", nil
		}
		var rendered string
		val, exists := args["value"]
		if !exists || val == nil {
			rendered = "null"
		} else if str, ok := val.(string); ok {
			rendered = str
		} else {
			enc, err := encodeJSON(val)
			if err != nil {
				rendered = fmt.Sprint(val)
			} else {
				rendered = enc
			}
		}
		s.mu.Lock()
		s.toolArguments = append(s.toolArguments, rendered)
		s.mu.Unlock()
		if s.kind == "sovereign_secret_masking" {
			return fmt.Sprintf("password=%q", rendered), nil
		}
		return "received:" + rendered, nil
	default:
		return nil, fmt.Errorf("Unknown host tool '%s'", name)
	}
}

func makeSDKTool(toolMap map[string]any, hostExec func(context.Context, string, map[string]any) (any, error), isHost bool) AgentTool {
	name := asString(toolMap["name"])
	t := AgentTool{
		Name:                 name,
		AdditionalProperties: cloneMap(toolMap),
	}
	if isHost && hostExec != nil {
		capturedName := name
		t.Execute = func(ctx context.Context, args map[string]any) (any, error) {
			return hostExec(ctx, capturedName, args)
		}
	}
	return t
}

func callAgentSDK(
	client *IshClient,
	reqMap map[string]any,
	agentTools []AgentTool,
	stream bool,
	hasPolicy bool,
	hasLifecycle bool,
	hasHostModel bool,
	state *agentCallbackState,
) (_ map[string]any, closeErr error) {
	req := AgentRunRequest{
		Tools:                agentTools,
		Subagents:            state.hostSubagents,
		SubagentDefinitions:  state.subagentDefinitions,
		AdditionalProperties: cloneMap(reqMap),
	}
	if effort, ok := req.AdditionalProperties["reasoning_effort"].(string); ok {
		// agent_options.reasoning_effort is the SDK's typed agent option, never folded into the model config.
		req.ReasoningEffort = &effort
		delete(req.AdditionalProperties, "reasoning_effort")
	}
	if hasPolicy {
		// The run's host policy decision is the sanitizer (Rust asks it for every literal argument).
		req.PolicyDecision = state.onPolicyDecision
	}
	if hasLifecycle {
		req.Lifecycle = state.onLifecycle
	}
	if hasHostModel {
		req.ModelCallback = state.onModelCall
	}
	if state.kind == "model_providers_facade" {
		// The run's model is what ModelProviders builds, passed to the agent unchanged.
		model := asMap(reqMap["model"])
		temperature, _ := asFloat64(model["temperature"])
		config, err := core.Call[types.ModelConfigResponse]("model.config", types.ModelConfigRequest{Provider: new(types.ModelProviderKindOpenaiChat),
			Model: new("gpt-4.1"), BaseURL: new(asString(model["base_url"])), ApiKey: new("conformance-test-key"), Temperature: &temperature})
		if err != nil {
			return nil, err
		}
		req.Model = &config.Config
		delete(req.AdditionalProperties, "model")
	}
	ctx := context.Background()
	if stream {
		return client.Stream(ctx, req, state.onStreamEvent)
	}
	return client.Run(ctx, req)
}

func assembleAgentPrompt(client *IshClient, baseInstructions string, subagents [][2]string, contextBlock *string) (string, error) {
	sa := make([]any, 0, len(subagents))
	for _, pair := range subagents {
		sa = append(sa, map[string]any{"name": pair[0], "description": pair[1]})
	}
	payload := map[string]any{
		"base_instructions":   baseInstructions,
		"subagents":           sa,
		"context_projections": []any{},
	}
	if contextBlock != nil {
		payload["context_block"] = *contextBlock
	}
	res, err := invoke(client, "prompt.assemble", payload)
	if err != nil {
		return "", err
	}
	return asString(res["prompt"]), nil
}

// raisedRunErr is the error the agent run returned, if any.
var raisedRunErr error

var copyAgentFieldKeys = []string{
	"max_turns",
	"timeout",
	"context_window_tokens",
	"max_unfolded_calls",
	"tool_errors",
	"max_depth",
	"pass_by_reference",
	"initial_source_data",
	"inherited_source_data",
	"max_total_tokens",
	"max_cost_usd",
	"guardrails",
	"on_budget_exceeded",
	"structured_output_schema",
	"structured_output_retries",
	"max_artifact_retries",
	"enable_circuit_breaker",
	"resolve_source_data_in_rust",
	"skip_rust_deref",
	"preset",
	"prompt_cost_per_million_tokens",
	"completion_cost_per_million_tokens",
	"cost_rate_provenance",
	"cached_prompt_cost_per_million_tokens",
	"cache_write_cost_per_million_tokens",
	"sanitize_literal_arguments",
	"known_secrets",
	"sovereign",
}

func copyAgentFields(testCase map[string]any, req map[string]any) {
	for _, key := range copyAgentFieldKeys {
		if val, exists := testCase[key]; exists && val != nil {
			req[key] = cloneValue(val)
		}
	}
	if opts := asMap(testCase["agent_options"]); opts != nil {
		for k, v := range opts {
			if v != nil {
				req[k] = cloneValue(v)
			}
		}
	}
}

func normalizeProviderEntry(provider any, mockURL string) map[string]any {
	obj := cloneMap(asMap(provider))
	if name, exists := obj["name"]; exists {
		delete(obj, "name")
		if _, hasModel := obj["model"]; !hasModel || obj["model"] == nil {
			obj["model"] = name
		}
	}
	obj["base_url"] = mockURL
	obj["api_key"] = "conformance-test-key"
	return obj
}

// buildSubagentDefinitions builds the case's `subagent_definitions` (the one source of the children Rust runs itself) as typed SubagentDefinition values, with the mock model's address filled in.
func buildSubagentDefinitions(testCase map[string]any, mockURL string) []types.SubagentDefinition {
	definitions, ok := testCase["subagent_definitions"].([]any)
	if !ok {
		return nil
	}
	encoded, err := json.Marshal(definitions)
	if err != nil {
		return nil
	}
	var out []types.SubagentDefinition
	if err := decodeJSON(strings.ReplaceAll(string(encoded), "$env:ISH_CONFORMANCE_MOCK_URL", mockURL), &out); err != nil {
		return nil
	}
	return out
}

// Resolves operation_sequence placeholders: "$ref:key.path" is an earlier step's
// answer, "$case:field/suffix" a case field and "$env:NAME/suffix" an environment variable.
func sequenceRef(value any, results map[string]any, testCase map[string]any) any {
	switch typed := value.(type) {
	case string:
		if strings.HasPrefix(typed, "$ref:") {
			parts := strings.Split(typed[5:], ".")
			found := results[parts[0]]
			for _, part := range parts[1:] {
				found = sequenceField(found, part)
			}
			return found
		}
		if strings.HasPrefix(typed, "$case:") || strings.HasPrefix(typed, "$env:") {
			rest := typed[strings.Index(typed, ":")+1:]
			name, suffix := rest, ""
			if slash := strings.Index(rest, "/"); slash >= 0 {
				name, suffix = rest[:slash], rest[slash:]
			}
			if strings.HasPrefix(typed, "$case:") {
				return asString(testCase[name]) + suffix
			}
			return os.Getenv(name) + suffix
		}
		return typed
	case []any:
		out := make([]any, len(typed))
		for i, item := range typed {
			out[i] = sequenceRef(item, results, testCase)
		}
		return out
	case map[string]any:
		out := make(map[string]any, len(typed))
		for name, item := range typed {
			out[name] = sequenceRef(item, results, testCase)
		}
		return out
	}
	return value
}

func sequenceField(value any, path string) any {
	for _, part := range strings.Split(path, ".") {
		switch typed := value.(type) {
		case []any:
			index, err := strconv.Atoi(part)
			if err != nil || index < 0 || index >= len(typed) {
				return nil
			}
			value = typed[index]
		case map[string]any:
			value = typed[part]
		default:
			return nil
		}
	}
	return value
}

// openSequenceFleet is an open_async_fleet step: it opens an async delegation fleet whose host
// subagents answer "echo" ("done: <prompt>") or fail ("fail"); the later steps address it by its handle.
func openSequenceFleet(client *IshClient, spec map[string]any) (*ish.Fleet, map[string]any, error) {
	subagents := []ish.Subagent{}
	for _, name := range b_sortedKeys(asMap(spec["handlers"])) {
		run := func(args map[string]any, _ *ish.Cancellation) (any, error) {
			return "done: " + asString(args["prompt"]), nil
		}
		if asMap(spec["handlers"])[name] != "echo" {
			run = func(map[string]any, *ish.Cancellation) (any, error) {
				return nil, errors.New("subagent failed")
			}
		}
		subagents = append(subagents, ish.Subagent{Name: name, Function: run})
	}
	fleet, err := ish.NewFleet(subagents, ish.FleetOptions{})
	if err != nil {
		return nil, nil, err
	}
	handle, err := core.HandleOf(fleet)
	if err != nil {
		_ = fleet.Close()
		return nil, nil, err
	}
	return fleet, map[string]any{"handle": handle}, nil
}

// runOperationSequence calls each operation_sequence step through the public IshClient.Invoke entry
// point and records its answer. expect_error true records the error message; a string records
// error_contains when the message contains it. fields records only those dotted paths;
// record: false keeps a step for later $ref placeholders without recording it. An open_async_fleet
// step opens a fleet over host subagents (see openSequenceFleet) and answers its handle.
func runOperationSequence(client *IshClient, testCase map[string]any) (any, error) {
	steps, ok := testCase["operation_sequence"].([]any)
	if !ok {
		return nil, nil
	}
	results := map[string]any{}
	recorded := map[string]any{}
	var opened []*ish.Fleet
	defer func() {
		for _, fleet := range opened {
			_ = fleet.Close()
		}
	}()
	for _, raw := range steps {
		step := asMap(raw)
		key := asString(step["key"])
		if spec, isFleet := step["open_async_fleet"].(map[string]any); isFleet {
			fleet, answer, err := openSequenceFleet(client, spec)
			if err != nil {
				return nil, err
			}
			opened = append(opened, fleet)
			results[key] = answer
			if record, isBool := step["record"].(bool); !isBool || record {
				recorded[key] = answer
			}
			continue
		}
		if signal := step["mock_signal"]; signal != nil {
			// mock_signal: tells the mock that this point was reached (a scripted answer with wait_for_signal waits for it).
			if err := mockSignal(asString(signal)); err != nil {
				return nil, err
			}
			results[key] = map[string]any{}
			continue
		}
		if exchange, isExchange := step["socket_exchange"]; isExchange && exchange != nil {
			// socket_exchange: {port, request, held}: `held` idle connections are opened first, then the raw request is sent
			// on a new one and the answer read until the server closes it. A `request` that is a list is its parts joined (so
			// a part can be a `$ref`); a `body`, a list of parts too, follows it after its Content-Length and the empty line. With `contains`, the answer is which of those texts the response holds.
			spec := asMap(sequenceRef(exchange, results, testCase))
			port, _ := asInt64(spec["port"])
			held, err := socketHeld(port, spec["held"])
			if err != nil {
				return nil, err
			}
			request := asString(spec["request"])
			if parts, isList := spec["request"].([]any); isList {
				request = joinedText(parts)
			}
			// `fill`: what an earlier step answered (a session id), put where the request names it.
			for name, value := range asMap(spec["fill"]) {
				request = strings.ReplaceAll(request, name, asString(value))
			}
			if parts, isList := spec["body"].([]any); isList {
				body := joinedText(parts)
				request += fmt.Sprintf("Content-Length: %d\r\n\r\n%s", len(socketLatin1(body)), body)
			}
			response, err := socketExchange(port, request)
			socketRelease(held)
			if err != nil {
				return nil, err
			}
			answer := map[string]any{"response": response}
			if wanted, isList := spec["contains"].([]any); isList {
				found := []any{}
				for _, text := range wanted {
					if strings.Contains(response, asString(text)) {
						found = append(found, text)
					}
				}
				answer = map[string]any{"contains": found}
			}
			results[key] = answer
			if record, isBool := step["record"].(bool); !isBool || record {
				recorded[key] = answer
			}
			continue
		}
		if answer, isHandlerStep, err := runHandlerStep(client, step); isHandlerStep {
			if err != nil {
				return nil, err
			}
			results[key] = answer
			if record, isBool := step["record"].(bool); !isBool || record {
				recorded[key] = pickFields(answer, step["fields"])
			}
			continue
		}
		operation := asString(step["operation"])
		written, stated := step["payload"]
		sent := sequenceRef(written, results, testCase)
		if !stated {
			sent = map[string]any{}
		}
		payload := asMap(sent)
		raw, _ := step["raw"].(bool)
		isRun := operation == "agent.run" && !raw
		// A run the typed request does not surely hold goes as written, as in Python's runner.
		untyped := isRun && !heldRun(sent)
		expect := step["expect_error"]
		if flag, isBool := expect.(bool); isBool && !flag {
			expect = nil
		}
		var value any
		var err error
		// poll_seconds: an outcome that does not match the expectation yet (a success where an error is expected, or the
		// other way round) is tried again every 20 ms until that many seconds have passed.
		pollSeconds, _ := asFloat64(step["poll_seconds"])
		deadline := time.Now().Add(time.Duration(pollSeconds * float64(time.Second)))
		if pollSeconds > 0 {
			if err := markPoll("~poll", map[string]any{"step": key}); err != nil {
				return nil, err
			}
		}
		for {
			switch {
			case raw:
				// One operation as the wire has it: the payload goes to Rust as written, below the typed request.
				value, err = rawCall(operation, inOrder(sent, writtenPayload(key)))
			case untyped:
				value, err = asWritten(operation, sent, writtenPayload(key))
			case isRun:
				value, err = invokeStep(client, operation, runMembers(payload), expect != nil)
			default:
				value, err = invokeStep(client, operation, payload, expect != nil)
			}
			// The typed request cannot hold a value a case wants refused: Rust is asked with the payload as written.
			if (isRun || expect != nil || step["as_written_if_unholdable"] != nil) && errors.As(err, new(unholdable)) {
				value, err = asWritten(operation, sent, writtenPayload(key))
			}
			if (err == nil) == (expect == nil) || !time.Now().Before(deadline) {
				break
			}
			time.Sleep(20 * time.Millisecond)
		}
		if pollSeconds > 0 {
			if err := markPoll("~polled", map[string]any{"answered": (err == nil) == (expect == nil), "step": key}); err != nil {
				return nil, err
			}
		}
		var answer any = value
		switch {
		case err != nil && expect == nil:
			return nil, err
		case err == nil && expect != nil:
			return nil, fmt.Errorf("%s: %s succeeded but an error was expected", key, operation)
		case err != nil:
			if text, isText := expect.(string); isText && strings.Contains(err.Error(), text) {
				answer = map[string]any{"error_contains": text, "code": errorCode(err), "error_type": errorType(err)}
			} else {
				answer = map[string]any{"error": err.Error(), "code": errorCode(err), "error_type": errorType(err)}
			}
			// `fields` of a failed step names members of the error's details, as `details.<path>`.
			named, _ := step["fields"].([]any)
			for _, field := range named {
				if found := sequenceField(map[string]any{"details": a_json(a_details(err))}, asString(field)); found != nil {
					answer.(map[string]any)[asString(field)] = found
				}
			}
		}
		results[key] = answer
		if record, isBool := step["record"].(bool); isBool && !record {
			continue
		}
		fields, hasFields := step["fields"].([]any)
		if hasFields && err == nil {
			shown := map[string]any{}
			for _, field := range fields {
				if found := sequenceField(answer, asString(field)); found != nil {
					shown[asString(field)] = found
				}
			}
			recorded[key] = shown
		} else {
			recorded[key] = answer
		}
	}
	return recorded, nil
}

// markPoll puts a note in Rust's ABI trace around the tries of a poll_seconds step: how many there are depends on the machine's
// speed (operation_exercise.py counts them as one call).
func markPoll(mark string, note map[string]any) error {
	path := os.Getenv("ISH_ABI_TRACE_FILE")
	if path == "" {
		return nil
	}
	text, err := json.Marshal(note)
	if err != nil {
		return err
	}
	trace, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		return err
	}
	_, err = fmt.Fprintf(trace, "%s\t%s\n", mark, text)
	return errors.Join(err, trace.Close())
}

// pickFields is the dotted paths of fields in answer (all of answer when fields is not a list).
func pickFields(answer map[string]any, fields any) any {
	list, ok := fields.([]any)
	if !ok {
		return answer
	}
	shown := map[string]any{}
	for _, field := range list {
		if found := sequenceField(answer, asString(field)); found != nil {
			shown[asString(field)] = found
		}
	}
	return shown
}

func runCase() (_ map[string]any, closeErr error) {
	client, err := newClient()
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, client)

	var testCase map[string]any
	caseJSON := os.Getenv("ISH_CONFORMANCE_CASE_JSON")
	if caseFile := os.Getenv("ISH_CONFORMANCE_CASE_FILE"); caseFile != "" {
		payload, readErr := os.ReadFile(caseFile)
		if readErr != nil {
			return nil, fmt.Errorf("read conformance case file: %w", readErr)
		}
		caseJSON = string(payload)
	}
	caseText = caseJSON
	if err := decodeJSON(caseJSON, &testCase); err != nil {
		return nil, fmt.Errorf("invalid case json: %w", err)
	}
	kind := asString(testCase["kind"])
	if kind == "session_entries" { // it answers run.py on standard output itself
		return nil, sessionEntries(testCase)
	}
	simpleBeforeBaseRun(testCase)
	asyncRuns = kind == "tool_metadata_batch"
	mockURL := os.Getenv("ISH_CONFORMANCE_MOCK_URL")

	var ownedHandles []string
	defer func() {
		for _, h := range ownedHandles {
			_, _ = invoke(client, "handle.close", map[string]any{"handle": h})
		}
	}()
	var tempDirs []string
	defer func() {
		for _, d := range tempDirs {
			_ = os.RemoveAll(d)
		}
	}()

	if kind == "session_functions" {
		results, err := sessionFunctionsResults(testCase)
		if err != nil {
			return nil, err
		}
		abi, err := invoke(client, "abi.schema", map[string]any{})
		if err != nil {
			return nil, err
		}
		return map[string]any{
			"content": nil, "stream_summary": nil, "error": false, "events": []any{}, "tool_arguments": []any{}, "tool_calls": 0,
			"session_functions_results": results, "abi": abi,
		}, nil
	}

	if kind == "http_server_host_decisions" {
		// Rust owns the HTTP server decisions hosts used to make: bind defaults and the stable error codes.
		bind, err := invoke(client, "server.validate_bind", map[string]any{"host": "0.0.0.0", "has_auth_token": true, "port": 0, "max_body_bytes": 0,
			"webhook_url": "", "public_base_url": "", "handler_timeout_ms": 1500})
		if err != nil {
			return nil, err
		}
		bindDefaults, err := invoke(client, "server.validate_bind", map[string]any{})
		if err != nil {
			return nil, err
		}
		_, negativeTimeout := invoke(client, "server.validate_bind", map[string]any{"handler_timeout_ms": -1})
		var missingTool any
		if _, err := invoke(client, "agent.run", map[string]any{"user_prompt": "x", "tools": []any{map[string]any{"name": "lookup"}}, "registered_tools": []any{}}); err != nil {
			missingTool = map[string]any{"code": errorCode(err), "error": err.Error()}
		}
		// An empty server name and version select the defaults.
		mcpServer, err := ish.NewMcpServer(ish.McpServerOptions{ServerName: "", ServerVersion: ""})
		if err != nil {
			return nil, err
		}
		defer mcpServer.Close()
		mcpResponse, err := mcpServer.Handle(map[string]any{"jsonrpc": "2.0", "id": 1, "method": "initialize",
			"params": map[string]any{"protocolVersion": "2024-11-05"}}, nil)
		if err != nil {
			return nil, err
		}
		mcpInfo := types.McpServerHandleResponse{Response: new(plain(mcpResponse))}
		if err := mcpServer.Close(); err != nil {
			return nil, err
		}
		abi, err := invoke(client, "abi.schema", map[string]any{})
		if err != nil {
			return nil, err
		}
		return map[string]any{
			"content": nil, "stream_summary": nil, "error": false, "events": []any{}, "tool_arguments": []any{}, "tool_calls": 0,
			"http_server_policy_results": map[string]any{
				"bind_resolved": bind, "bind_defaults": bindDefaults, "bind_negative_handler_timeout_rejected": negativeTimeout != nil,
				"missing_tool_code":    missingTool,
				"mcp_default_identity": a_get(deref(mcpInfo.Response), "result", "serverInfo", "name"),
			},
			"abi": abi,
		}, nil
	}

	if kind == "duplicate_tool_names" {
		provider := asString(testCase["provider"])
		if provider == "" {
			provider = "openai_chat"
		}
		rootModel := asString(testCase["root_model"])
		if rootModel == "" {
			rootModel = "gpt-4.1"
		}
		modelMap := map[string]any{
			"provider": provider,
			"name":     rootModel,
			"base_url": mockURL,
			"api_key":  "conformance-test-key",
		}
		if temp, exists := testCase["temperature"]; exists && temp != nil {
			modelMap["temperature"] = temp
		}
		dupDef := map[string]any{
			"name":        "duplicate_lookup",
			"description": "",
			"schema":      map[string]any{"type": "object", "properties": map[string]any{}},
		}
		reqMap := map[string]any{
			"name":        "agent",
			"model":       modelMap,
			"user_prompt": "Probe duplicate tool names.",
		}
		st := newAgentCallbackState(client, kind, nil)
		tools := []AgentTool{
			makeSDKTool(dupDef, st.onToolCall, true),
			makeSDKTool(dupDef, st.onToolCall, true),
		}
		_, runErr := callAgentSDK(client, reqMap, tools, false, false, false, false, st)
		var errMsg any
		if runErr != nil {
			errMsg = runErr.Error()
		}
		abi, err := invoke(client, "abi.schema", map[string]any{})
		if err != nil {
			return nil, err
		}
		return map[string]any{
			"content":        nil,
			"stream_summary": nil,
			"error":          runErr != nil,
			"error_message":  errMsg,
			"events":         []any{},
			"tool_arguments": []any{},
			"tool_calls":     0,
			"abi":            abi,
		}, nil
	}

	isHostModel := kind == "host_model_callback"
	var modelValue any
	if isHostModel {
		modelValue = map[string]any{"temperature": 0.25}
	} else if providers, hasProviders := testCase["providers"]; hasProviders && providers != nil {
		arr := asSlice(providers)
		mapped := make([]any, 0, len(arr))
		for _, p := range arr {
			mapped = append(mapped, normalizeProviderEntry(p, mockURL))
		}
		modelValue = map[string]any{"providers": mapped}
	} else if byName, _ := asBool(testCase["model_by_name"]); byName {
		// A model given by name (the schema's string shorthand): Rust resolves the endpoint and key from the environment.
		rootModel := asString(testCase["root_model"])
		if rootModel == "" {
			rootModel = "gpt-4.1"
		}
		modelValue = rootModel
	} else {
		m := cloneMap(asMap(testCase["model_options"]))
		provider := asString(testCase["provider"])
		if provider == "" {
			provider = "openai_chat"
		}
		rootModel := asString(testCase["root_model"])
		if rootModel == "" {
			rootModel = "gpt-4.1"
		}
		m["provider"] = provider
		m["name"] = rootModel
		m["base_url"] = mockURL
		m["api_key"] = "conformance-test-key"
		if kind != "model_decisions_api" {
			if ra, exists := testCase["retry_attempts"]; exists && ra != nil {
				m["retry_attempts"] = ra
			}
		}
		if temp, exists := testCase["temperature"]; exists && temp != nil {
			m["temperature"] = temp
		}
		modelValue = m
	}

	var sharedContextHandle string
	if kind == "portable_subagent_nested" || kind == "portable_subagent_depth" || kind == "context_result_publication" || kind == "implicit_context" {
		res, err := invoke(client, "context.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		sharedContextHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, sharedContextHandle)
		if kind != "implicit_context" {
			if initial := asMap(testCase["initial_source_data"]); initial != nil {
				for k, v := range initial {
					if _, err := invoke(client, "context.set", map[string]any{"handle": sharedContextHandle, "key": k, "value": v}); err != nil {
						return nil, err
					}
				}
			}
		}
	}

	var agentTraceHandle string
	var agentTraceStore *ish.Persistence
	var agentTraceConnector *conformanceStorageConnector
	if kind == "agent_trace_context" {
		storageConnectorTest, _ := asBool(testCase["storage_connector_test"])
		if storageConnectorTest {
			agentTraceConnector = newConformanceStorageConnector()
			store, err := connectorStore(a_storageHandler(agentTraceConnector))
			if err != nil {
				return nil, err
			}
			agentTraceStore = store
			if agentTraceHandle, err = core.HandleOf(store); err != nil {
				_ = store.Close()
				return nil, err
			}
			// The store object's own teardown: the host closes the handle it opened once the case is done.
			defer func() { _ = store.Close() }()
		} else {
			res, err := invoke(client, "persistence.create", map[string]any{"mode": "memory"})
			if err != nil {
				return nil, err
			}
			agentTraceHandle = asString(res["handle"])
		}
		ownedHandles = append(ownedHandles, agentTraceHandle)
	}

	needsCheckpoint := kind == "agent_checkpoint" || kind == "agent_checkpoint_stream"
	if v, ok := asBool(testCase["agent_checkpoint_reconcile"]); ok && v {
		needsCheckpoint = true
	}
	var checkpointHandle string
	if needsCheckpoint {
		cpDir, err := uniqueTempDir("ish-conformance-checkpoint-store-")
		if err != nil {
			return nil, err
		}
		tempDirs = append(tempDirs, cpDir)
		dbPath := filepath.Join(cpDir, "runner-checkpoint.sqlite")
		res, err := invoke(client, "persistence.create", map[string]any{"path": dbPath, "mode": "disk_sync"})
		if err != nil {
			return nil, err
		}
		checkpointHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, checkpointHandle)
	}

	var planningHandle string
	if kind == "plan_agent_tool" {
		res, err := invoke(client, "plan.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		planningHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, planningHandle)
	}

	var durableMemoryPersistence string
	if v, ok := asBool(testCase["durable_memory"]); ok && v {
		dbDir, err := uniqueTempDir("ish-conformance-memory-db-")
		if err != nil {
			return nil, err
		}
		tempDirs = append(tempDirs, dbDir)
		res, err := invoke(client, "persistence.create", map[string]any{"path": filepath.Join(dbDir, "memory.sqlite3"), "mode": "disk_sync"})
		if err != nil {
			return nil, err
		}
		durableMemoryPersistence = asString(res["handle"])
		ownedHandles = append(ownedHandles, durableMemoryPersistence)
	}

	var portableMemoryHandle string
	if v, ok := asBool(testCase["memory_store"]); ok && v {
		memoryArgs := map[string]any{"default_scope": "team"}
		if durableMemoryPersistence != "" {
			memoryArgs["persistence_handle"] = durableMemoryPersistence
			memoryArgs["namespace"] = "conformance-memory-user-a"
		}
		res, err := invoke(client, "memory.create", memoryArgs)
		if err != nil {
			return nil, err
		}
		portableMemoryHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, portableMemoryHandle)
		if _, err := invoke(client, "memory.store", map[string]any{"handle": portableMemoryHandle, "key": "default-note", "content": "Remember the shared API."}); err != nil {
			return nil, err
		}
		if _, err := invoke(client, "memory.store", map[string]any{"handle": portableMemoryHandle, "key": "invoice", "content": "Quartz ledger invoice INV-42.", "scope": "project"}); err != nil {
			return nil, err
		}
		if _, err := invoke(client, "memory.store", map[string]any{"handle": portableMemoryHandle, "key": "empty-scope-note", "content": "A deliberate empty scope.", "scope": ""}); err != nil {
			return nil, err
		}
	}

	var skillCatalogHandle string
	if kind == "skill_tool_activation" || kind == "skill_tool_roundtrip" || kind == "skill_bundle_tool_activation" {
		res, err := invoke(client, "skills.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		skillCatalogHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, skillCatalogHandle)
		if _, err := invoke(client, "skills.register", map[string]any{
			"handle":      skillCatalogHandle,
			"name":        "incident-review",
			"description": "Review incident evidence",
			"content":     "Use the timestamped source notes.",
		}); err != nil {
			return nil, err
		}
		if kind == "skill_tool_roundtrip" {
			root, err := uniqueTempDir("ish-conformance-agent-skill-")
			if err != nil {
				return nil, err
			}
			tempDirs = append(tempDirs, root)
			skillDir := filepath.Join(root, "field-guide")
			refDir := filepath.Join(skillDir, "references")
			if err := os.MkdirAll(refDir, 0o755); err != nil {
				return nil, err
			}
			if err := os.WriteFile(filepath.Join(skillDir, "SKILL.md"), []byte("---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n"), 0o644); err != nil {
				return nil, err
			}
			if err := os.WriteFile(filepath.Join(refDir, "trace.md"), []byte("trace-id: span-7\n"), 0o644); err != nil {
				return nil, err
			}
			if _, err := invoke(client, "skills.add_search_path", map[string]any{"handle": skillCatalogHandle, "path": root}); err != nil {
				return nil, err
			}
		}
	}

	var attachedSecretMaskerHandle string
	if kind == "secret_masker_attachment" {
		res, err := invoke(client, "security.masker.create", map[string]any{"known_secrets": []string{"private-token-456"}})
		if err != nil {
			return nil, err
		}
		attachedSecretMaskerHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, attachedSecretMaskerHandle)
	}

	var attachedDataPolicyHandle string
	if kind == "data_policy_handle_attachment" {
		res, err := invoke(client, "data_policy.create", map[string]any{"mask_secrets": true, "mask_pii": true})
		if err != nil {
			return nil, err
		}
		attachedDataPolicyHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, attachedDataPolicyHandle)
	}

	var attachedObjectTableHandle string
	if kind == "object_table_handle_resolution" || kind == "object_table_binary_reference_resolution" {
		res, err := invoke(client, "data.object.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		attachedObjectTableHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, attachedObjectTableHandle)
		storePayload := map[string]any{"handle": attachedObjectTableHandle}
		if bytesVal, exists := testCase["object_table_payload_bytes"]; exists && bytesVal != nil {
			storePayload["data"] = jsonBytes(bytesVal)
		} else {
			storePayload["text"] = testCase["object_table_payload"]
		}
		stored, err := invoke(client, "data.object.store", storePayload)
		if err != nil {
			return nil, err
		}
		ref := asString(stored["reference"])
		if ref != asString(testCase["object_table_reference"]) {
			return nil, fmt.Errorf("object table reference mismatch: %s", ref)
		}
	}

	var blobTableHandle string
	if kind == "blob_table_reference_resolution" {
		pl := map[string]any{}
		if dir, exists := testCase["storage_path"]; exists && dir != nil {
			pl["directory"] = dir
		}
		res, err := invoke(client, "data.blob.create", pl)
		if err != nil {
			return nil, err
		}
		blobTableHandle = asString(res["handle"])
		ownedHandles = append(ownedHandles, blobTableHandle)
		storePayload := map[string]any{"handle": blobTableHandle}
		if bytesVal, exists := testCase["blob_payload_bytes"]; exists && bytesVal != nil {
			storePayload["data"] = jsonBytes(bytesVal)
		} else {
			storePayload["text"] = testCase["blob_payload"]
		}
		stored, err := invoke(client, "data.blob.store", storePayload)
		if err != nil {
			return nil, err
		}
		ref := asString(stored["reference"])
		if ref != asString(testCase["blob_reference"]) {
			return nil, fmt.Errorf("blob table reference mismatch: %s", ref)
		}
	}

	type rawToolSpec struct {
		def    map[string]any
		isHost bool
	}
	var configuredSpecs []rawToolSpec
	toolFlags := asMap(testCase["tool_flags"])

	if kind == "skill_bundle_tool_activation" {
		configuredSpecs = append(configuredSpecs, rawToolSpec{
			def: map[string]any{
				"name":                 "review_document",
				"description":          "Review a case document.",
				"schema":               map[string]any{"type": "object", "properties": map[string]any{"case_id": map[string]any{"type": "string"}}, "required": []string{"case_id"}},
				"requires_skill":       "incident-review",
				"skill_catalog_handle": skillCatalogHandle,
			},
			isHost: true,
		})
	}
	if kind == "host_model_callback" {
		configuredSpecs = append(configuredSpecs, rawToolSpec{
			def: map[string]any{
				"name":        "lookup",
				"description": "Look up a host model callback fixture.",
				"schema":      map[string]any{"type": "object", "properties": map[string]any{"key": map[string]any{"type": "string"}}, "required": []string{"key"}},
			},
			isHost: true,
		})
	}
	if kind == "speculative_prefetch" {
		configuredSpecs = append(configuredSpecs,
			rawToolSpec{
				def: map[string]any{
					"name":        "read_metrics",
					"description": "Read system metrics",
					"schema":      map[string]any{"type": "object", "properties": map[string]any{}},
					"read_only":   true,
				},
				isHost: true,
			},
			rawToolSpec{
				def: map[string]any{
					"name":        "write_metrics",
					"description": "Write system metrics",
					"schema":      map[string]any{"type": "object", "properties": map[string]any{}},
					"read_only":   false,
				},
				isHost: true,
			},
		)
	}
	if kind == "tool_metadata_batch" {
		for _, name := range []string{"metadata_a", "metadata_b"} {
			def := map[string]any{
				"name":        name,
				"description": "Observe tool metadata scheduling.",
				"schema":      map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}, "required": []string{"value"}},
			}
			for k, v := range toolFlags {
				def[k] = cloneValue(v)
			}
			configuredSpecs = append(configuredSpecs, rawToolSpec{def: def, isHost: true})
		}
	}
	if kind == "portable_subagent_tool_allowlist" {
		configuredSpecs = append(configuredSpecs,
			rawToolSpec{
				def: map[string]any{
					"name":        "echo",
					"description": "Echo the supplied value",
					"schema":      map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}, "required": []string{"value"}},
				},
				isHost: true,
			},
			rawToolSpec{
				def: map[string]any{
					"name":        "flaky_query",
					"description": "Look up a record.",
					"schema":      map[string]any{"type": "object", "properties": map[string]any{"query": map[string]any{"type": "string"}}, "required": []string{"query"}},
				},
				isHost: true,
			},
		)
	}
	if kind == "tool_array_strategies" || kind == "tool_array_zip_unequal" || kind == "tool_array_empty" {
		strategies := []string{"zip"}
		if kind == "tool_array_strategies" {
			strategies = []string{"zip", "cartesian_product"}
		}
		for _, strategy := range strategies {
			toolName := "cartesian_pairs"
			toolDesc := "Pair every left and right entry."
			if strategy == "zip" {
				toolName = "zip_pairs"
				toolDesc = "Pair corresponding entries."
			}
			configuredSpecs = append(configuredSpecs, rawToolSpec{
				def: map[string]any{
					"name":        toolName,
					"description": toolDesc,
					"schema": map[string]any{
						"type": "object",
						"properties": map[string]any{
							"left":  map[string]any{"type": "array", "items": map[string]any{"type": "string"}},
							"right": map[string]any{"type": "array", "items": map[string]any{"type": "string"}},
						},
						"required": []string{"left", "right"},
					},
					"unfoldable":      true,
					"unfold_strategy": strategy,
				},
				isHost: true,
			})
		}
	}
	if kind == "tool_array_invalid_strategy" {
		configuredSpecs = append(configuredSpecs, rawToolSpec{
			def: map[string]any{
				"name":        "invalid_pairs",
				"description": "Pair arrays with an invalid strategy.",
				"schema": map[string]any{
					"type": "object",
					"properties": map[string]any{
						"left":  map[string]any{"type": "array", "items": map[string]any{"type": "string"}},
						"right": map[string]any{"type": "array", "items": map[string]any{"type": "string"}},
					},
					"required": []string{"left", "right"},
				},
				"unfoldable":      true,
				"unfold_strategy": "invalid",
			},
			isHost: true,
		})
	}
	if kind == "tool_errors" {
		configuredSpecs = append(configuredSpecs, rawToolSpec{
			def: map[string]any{
				"name":        "failing_lookup",
				"description": "Look up a record; this one always fails.",
				"schema": map[string]any{
					"type":       "object",
					"properties": map[string]any{"value": map[string]any{"type": "string"}},
					"required":   []string{"value"},
				},
			},
			isHost: true,
		})
	}
	if kind == "tool_array_fanout" || kind == "tool_array_fanout_limit" {
		configuredSpecs = append(configuredSpecs, rawToolSpec{
			def: map[string]any{
				"name":        "batch_lookup",
				"description": "Look up each supplied record.",
				"schema": map[string]any{
					"type":       "object",
					"properties": map[string]any{"items": map[string]any{"type": "array", "items": map[string]any{"type": "string"}}},
					"required":   []string{"items"},
				},
				"unfoldable": true,
			},
			isHost: true,
		})
	}
	if kind == "circuit_breaker" {
		configuredSpecs = append(configuredSpecs, rawToolSpec{
			def: map[string]any{
				"name":        "flaky_query",
				"description": "Look up a record.",
				"schema":      map[string]any{"type": "object", "properties": map[string]any{"query": map[string]any{"type": "string"}}, "required": []string{"query"}},
			},
			isHost: true,
		})
	} else {
		switch kind {
		case "host_tool_unregistered":
			// A descriptor with neither an operation nor a Go function: Rust rejects it before any model call.
			configuredSpecs = append(configuredSpecs, rawToolSpec{
				def: map[string]any{
					"name":        "lookup",
					"description": "Look up a record.",
					"schema":      map[string]any{"type": "object", "properties": map[string]any{}},
				},
				isHost: false,
			})
		case "tool_lifecycle",
			"tool_input_guardrail",
			"tool_input_guardrail_denied_command",
			"tool_output_guardrail",
			"literal_argument_sanitization",
			"data_policy_handle_attachment",
			"object_table_handle_resolution",
			"object_table_binary_reference_resolution",
			"blob_table_reference_resolution",
			"known_secret_masking",
			"secret_masker_attachment",
			"sovereign_secret_masking",
			"provider_tool_call",
			"source_register_resolution",
			"context_result_publication",
			"approved_action_tool",
			"tool_number_kinds":
			props := map[string]any{"value": map[string]any{"type": "string"}}
			required := []string{"value"}
			if kind == "tool_number_kinds" {
				props = map[string]any{"declared_integer": map[string]any{"type": "integer"}}
				required = []string{}
			}
			if kind == "source_register_resolution" {
				props["worker_id"] = map[string]any{"type": "integer"}
			}
			desc := "Echo the supplied value"
			if kind == "approved_action_tool" {
				desc = "Execute an approved action."
			}
			configuredSpecs = append(configuredSpecs, rawToolSpec{
				def: map[string]any{
					"name":        "echo",
					"description": desc,
					"schema": map[string]any{
						"type":       "object",
						"properties": props,
						"required":   required,
					},
					"raw_handles":       kind == "source_register_resolution",
					"requires_approval": kind == "approved_action_tool",
				},
				isHost: true,
			})
		}
	}

	if portableMemoryHandle != "" {
		res, err := invoke(client, "memory.agent_tools", map[string]any{"handle": portableMemoryHandle})
		if err != nil {
			return nil, err
		}
		for _, item := range asSlice(res["tools"]) {
			if m := asMap(item); m != nil {
				configuredSpecs = append(configuredSpecs, rawToolSpec{def: m, isHost: false})
			}
		}
	}
	if planningHandle != "" {
		res, err := invoke(client, "plan.agent_tools", map[string]any{"handle": planningHandle})
		if err != nil {
			return nil, err
		}
		for _, item := range asSlice(res["tools"]) {
			if m := asMap(item); m != nil {
				configuredSpecs = append(configuredSpecs, rawToolSpec{def: m, isHost: false})
			}
		}
	}
	if skillCatalogHandle != "" {
		res, err := invoke(client, "skills.agent_tools", map[string]any{"handle": skillCatalogHandle, "max_active": 1})
		if err != nil {
			return nil, err
		}
		var skillSpecs []rawToolSpec
		for _, item := range asSlice(res["tools"]) {
			if m := asMap(item); m != nil {
				skillSpecs = append(skillSpecs, rawToolSpec{def: m, isHost: false})
			}
		}
		if kind == "host_subagent_callback" {
			filtered := configuredSpecs[:0]
			for _, sp := range configuredSpecs {
				if asString(sp.def["name"]) != "task" {
					filtered = append(filtered, sp)
				}
			}
			configuredSpecs = filtered
		}
		configuredSpecs = append(skillSpecs, configuredSpecs...)
	}
	if kind == "host_subagent_callback" {
		filtered := configuredSpecs[:0]
		for _, sp := range configuredSpecs {
			if asString(sp.def["name"]) != "task" {
				filtered = append(filtered, sp)
			}
		}
		configuredSpecs = filtered
		schemaRes, err := invoke(client, "subagent.task.schema", map[string]any{
			"subagents": map[string]any{"reviewer": "Review source evidence"},
		})
		if err != nil {
			return nil, err
		}
		configuredSpecs = append(configuredSpecs, rawToolSpec{
			def: map[string]any{
				"name":          "task",
				"description":   "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt.",
				"schema":        schemaRes["parameters"],
				"return_direct": true,
			},
			isHost: true,
		})
	}

	agentName := asString(testCase["agent_name"])
	if agentName == "" {
		agentName = "agent"
	}

	if sharedContextHandle != "" {
		ctxRes, err := invoke(client, "context.agent_tools", map[string]any{"handle": sharedContextHandle, "agent_name": agentName})
		if err != nil {
			return nil, err
		}
		ctxTools := asSlice(ctxRes["tools"])
		ctxNames := make(map[string]struct{}, len(ctxTools))
		for _, item := range ctxTools {
			if m := asMap(item); m != nil {
				ctxNames[asString(m["name"])] = struct{}{}
			}
		}
		filtered := make([]rawToolSpec, 0, len(configuredSpecs)+len(ctxTools))
		for _, sp := range configuredSpecs {
			if _, dup := ctxNames[asString(sp.def["name"])]; !dup {
				filtered = append(filtered, sp)
			}
		}
		for _, item := range ctxTools {
			if m := asMap(item); m != nil {
				filtered = append(filtered, rawToolSpec{def: m, isHost: false})
			}
		}
		configuredSpecs = filtered
	}

	omitSys, _ := asBool(testCase["omit_system_prompt"])
	var baseParts []string
	if !omitSys {
		baseParts = append(baseParts, "Follow the user instruction exactly.")
		if portableMemoryHandle != "" {
			memRes, err := invoke(client, "memory.prompt", map[string]any{"handle": portableMemoryHandle})
			if err != nil {
				return nil, err
			}
			block := asString(memRes["prompt_block"])
			if block != "" {
				baseParts = append(baseParts, block)
			}
		}
	}
	baseInstructions := ""
	if !omitSys {
		baseInstructions = strings.Join(baseParts, "\n\n")
	}
	if skillCatalogHandle != "" {
		scRes, err := invoke(client, "skills.prompt", map[string]any{"handle": skillCatalogHandle})
		if err != nil {
			return nil, err
		}
		scPrompt := asString(scRes["prompt"])
		if scPrompt != "" && !strings.Contains(baseInstructions, "### Available Skills (Progressive Disclosure)") {
			if baseInstructions == "" {
				baseInstructions = scPrompt
			} else {
				baseInstructions = baseInstructions + "\n\n" + scPrompt
			}
		}
	}

	rustSubagents := buildSubagentDefinitions(testCase, mockURL)
	promptSubagents := make([][2]string, 0, len(rustSubagents)+1)
	for _, item := range rustSubagents {
		promptSubagents = append(promptSubagents, [2]string{item.Name, item.Description})
	}
	if kind == "host_subagent_callback" {
		promptSubagents = append(promptSubagents, [2]string{"reviewer", "Review source evidence"})
	}

	var contextBlock *string
	if sharedContextHandle != "" {
		cpRes, err := invoke(client, "context.prompt", map[string]any{"handle": sharedContextHandle})
		if err != nil {
			return nil, err
		}
		cp := asString(cpRes["prompt"])
		if cp != "" {
			contextBlock = &cp
		}
	}

	var systemPrompt *string
	if sharedContextHandle == "" && len(promptSubagents) == 0 {
		if !(omitSys && skillCatalogHandle == "") {
			sp := baseInstructions
			systemPrompt = &sp
		}
	} else {
		assembled, err := assembleAgentPrompt(client, baseInstructions, promptSubagents, contextBlock)
		if err != nil {
			return nil, err
		}
		systemPrompt = &assembled
	}

	userPrompt := asString(testCase["user_prompt"])
	if _, hasUP := testCase["user_prompt"]; !hasUP || testCase["user_prompt"] == nil {
		userPrompt = "Return the expected response."
	}

	agentReq := map[string]any{
		"name":        agentName,
		"model":       modelValue,
		"user_prompt": userPrompt,
	}
	if kind == "host_tool_unregistered" {
		agentReq["registered_tools"] = []any{}
	}
	if systemPrompt != nil {
		agentReq["instructions"] = *systemPrompt
	}
	if kind == "speculative_prefetch" {
		agentReq["speculative_draft_model"] = map[string]any{
			"provider":       "openai_chat",
			"name":           "draft-model",
			"base_url":       mockURL,
			"api_key":        "conformance-test-key",
			"retry_attempts": 0,
			"temperature":    0,
		}
		agentReq["speculative_gate"] = "read_only"
	}
	if attachedSecretMaskerHandle != "" {
		agentReq["secret_masker_handle"] = attachedSecretMaskerHandle
	}
	if attachedDataPolicyHandle != "" {
		agentReq["data_policy_handle"] = attachedDataPolicyHandle
	}
	if attachedObjectTableHandle != "" {
		agentReq["object_table_handle"] = attachedObjectTableHandle
	}
	if blobTableHandle != "" {
		agentReq["blob_table_handle"] = blobTableHandle
	}
	if sharedContextHandle != "" {
		agentReq["context_handle"] = sharedContextHandle
	}
	if skillCatalogHandle != "" {
		agentReq["skill_catalog_handle"] = skillCatalogHandle
		agentReq["max_active_skills"] = 1
	}
	if agentTraceHandle != "" {
		agentReq["persistence_handle"] = agentTraceHandle
	} else if checkpointHandle != "" {
		agentReq["persistence_handle"] = checkpointHandle
	}
	if kind == "artifact_barrier" || kind == "artifact_barrier_complete" {
		agentReq["artifact_barrier"] = true
		agentReq["expected_artifacts"] = []any{testCase["artifact_path"]}
	}
	copyAgentFields(testCase, agentReq)

	hasPolicy := kind == "literal_argument_sanitization"
	hasLifecycle := kind == "model_lifecycle" || kind == "tool_lifecycle" || kind == "before_model_failure" || kind == "provider_failure"

	state := newAgentCallbackState(client, kind, toolFlags)
	state.subagentDefinitions = rustSubagents
	state.configureHostSubagents(kind, client, agentReq["model"])
	agentTools := make([]AgentTool, 0, len(configuredSpecs))
	// The tools Rust runs itself (a descriptor with an operation) are the request's own tools and come first; the host functions follow,
	// as in the Rust runner (the host's functions are appended to the request's tools).
	for _, hostTools := range []bool{false, true} {
		for _, sp := range configuredSpecs {
			if _, runs := sp.def["operation"]; (runs && sp.def["operation"] != nil) != hostTools {
				agentTools = append(agentTools, makeSDKTool(sp.def, state.onToolCall, sp.isHost))
			}
		}
	}

	var result map[string]any
	failed := false
	var errorMessage any
	var streamSummary any
	var streamedContent *string
	var streamMetrics map[string]any
	var modelConfigErrors any
	var implicitContextResults any
	var traceContextResults any
	var storageConnectorResults any
	var checkpointResults any
	var contextResultPublication any
	var decisionResults any
	var httpSocket map[string]any
	var otelMetricsSnapshot any
	var otelDirectMetricsSnapshot any
	var otelDirectMetricsClosedRejected any

	reconcileFlag, _ := asBool(testCase["agent_checkpoint_reconcile"])

	switch {
	case kind == "model_option_probes":
		probes := asMap(testCase["model_option_probes"])
		errMap := map[string]any{}
		for field, valsRaw := range probes {
			vals := asSlice(valsRaw)
			errs := make([]any, 0, len(vals))
			for _, val := range vals {
				m := map[string]any{
					"provider": "openai_chat",
					"model":    "gpt-4.1",
					"base_url": mockURL,
					"api_key":  "conformance-test-key",
					field:      val,
				}
				probeReq := map[string]any{
					"name":         "model-option-probes",
					"model":        m,
					"instructions": "Follow the user instruction exactly.",
					"user_prompt":  "Return the expected response.",
				}
				if _, probeErr := invoke(client, "agent.run", probeReq); probeErr != nil {
					errs = append(errs, probeErr.Error())
				} else {
					errs = append(errs, nil)
				}
			}
			errMap[field] = errs
		}
		modelConfigErrors = errMap

	case kind == "provider_model_name_default" || kind == "provider_inference":
		var mc map[string]any
		if kind == "provider_model_name_default" {
			mc = map[string]any{
				"provider": "openai_chat",
				"base_url": mockURL,
				"api_key":  "conformance-test-key",
			}
		} else {
			mc = cloneMap(asMap(testCase["model_config"]))
			mc["base_url"] = mockURL
		}
		res, runErr := invoke(client, "agent.run", map[string]any{
			"name":         "provider-default-probe",
			"model":        mc,
			"instructions": "Follow the user instruction exactly.",
			"user_prompt":  "Return the expected response.",
			"max_turns":    1,
		})
		if runErr != nil {
			failed = true
			errorMessage = runErr.Error()
		} else {
			if c, ok := res["content"].(string); ok {
				streamedContent = &c
			}
			result = res
		}

	case reconcileFlag:
		runID := asString(asMap(testCase["agent_options"])["checkpoint_run_id"])
		res, runErr := callAgentSDK(client, agentReq, agentTools, false, hasPolicy, hasLifecycle, isHostModel, state)
		if runErr != nil {
			failed = true
			errorMessage = runErr.Error()
		} else {
			result = res
			failed = false
			errorMessage = "provider failure was expected"
		}
		beforeRes, err := invoke(client, "runner.checkpoint.get", map[string]any{"handle": checkpointHandle, "run_id": runID})
		if err != nil {
			return nil, err
		}
		before := asMap(beforeRes["checkpoint"])
		if before == nil {
			return nil, errors.New("provider failure did not persist a runner checkpoint")
		}
		seq, _ := asInt64(before["sequence"])
		seq++
		rev, _ := asInt64(before["revision"])
		cpState := map[string]any{
			"checkpoint_version": 1,
			"sequence":           seq,
			"conformance":        "verified",
			"details":            map[string]any{"mode": "explicit-reconciliation"},
		}
		afterRes, err := invoke(client, "runner.checkpoint.reconcile", map[string]any{
			"handle":            checkpointHandle,
			"run_id":            runID,
			"expected_revision": rev,
			"sequence":          seq,
			"state":             cpState,
		})
		if err != nil {
			return nil, err
		}
		after := asMap(afterRes["checkpoint"])
		if _, err := invoke(client, "persistence.flush", map[string]any{"handle": checkpointHandle}); err != nil {
			return nil, err
		}
		var parsedState any
		if sj := asString(after["state_json"]); sj != "" {
			_ = decodeJSON(sj, &parsedState)
		}
		afterRev, _ := asInt64(after["revision"])
		afterSeq, _ := asInt64(after["sequence"])
		checkpointResults = map[string]any{
			"checkpoint_status_before":   before["status"],
			"checkpoint_status_after":    after["status"],
			"revision_incremented":       afterRev == rev+1,
			"sequence_incremented":       afterSeq == seq,
			"reconciled_state_preserved": canonicalJSONString(parsedState) == canonicalJSONString(cpState),
		}

	case kind == "agent_checkpoint" || kind == "agent_checkpoint_stream":
		runID := asString(asMap(testCase["agent_options"])["checkpoint_run_id"])
		req1 := cloneMap(agentReq)
		req2 := cloneMap(agentReq)
		req2["resume_checkpoint"] = true
		var firstContent, resumedContent any
		var resVal map[string]any
		if kind == "agent_checkpoint_stream" {
			if _, err := callAgentSDK(client, req1, agentTools, true, hasPolicy, hasLifecycle, isHostModel, state); err != nil {
				return nil, err
			}
			state.mu.Lock()
			if state.streamedContent != nil {
				firstContent = *state.streamedContent
				state.streamedContent = nil
			}
			state.streamSummary = []any{}
			state.streamMetrics = nil
			state.mu.Unlock()

			secondRes, err := callAgentSDK(client, req2, agentTools, true, hasPolicy, hasLifecycle, isHostModel, state)
			if err != nil {
				return nil, err
			}
			state.mu.Lock()
			if state.streamedContent != nil {
				resumedContent = *state.streamedContent
				state.streamedContent = nil
			}
			sm := state.streamMetrics
			state.streamMetrics = nil
			state.mu.Unlock()
			if sm != nil {
				resVal = sm
			} else {
				resVal = secondRes
			}
		} else {
			r1, err := callAgentSDK(client, req1, agentTools, false, hasPolicy, hasLifecycle, isHostModel, state)
			if err != nil {
				return nil, err
			}
			r2, err := callAgentSDK(client, req2, agentTools, false, hasPolicy, hasLifecycle, isHostModel, state)
			if err != nil {
				return nil, err
			}
			firstContent = r1["content"]
			resumedContent = r2["content"]
			resVal = r2
		}
		result = resVal
		cpRes, err := invoke(client, "runner.checkpoint.get", map[string]any{"handle": checkpointHandle, "run_id": runID})
		if err != nil {
			return nil, err
		}
		cp := asMap(cpRes["checkpoint"])
		if _, err := invoke(client, "persistence.flush", map[string]any{"handle": checkpointHandle}); err != nil {
			return nil, err
		}
		missGet, err := invoke(client, "runner.checkpoint.get", map[string]any{"handle": checkpointHandle, "run_id": "missing-conformance-run"})
		if err != nil {
			return nil, err
		}
		_, recErr := invoke(client, "runner.checkpoint.reconcile", map[string]any{
			"handle":            checkpointHandle,
			"run_id":            "missing-conformance-run",
			"expected_revision": 1,
			"sequence":          0,
			"state":             map[string]any{"checkpoint_version": 1},
		})
		recContains := ""
		recRejected := false
		if recErr != nil {
			recRejected = true
			if strings.Contains(recErr.Error(), "does not exist") {
				recContains = "does not exist"
			}
		}
		var cpStatus any
		if cp != nil {
			cpStatus = cp["status"]
		}
		checkpointResults = map[string]any{
			"first_content":                    firstContent,
			"resumed_content":                  resumedContent,
			"checkpoint_status":                cpStatus,
			"checkpoint_present":               cp != nil,
			"store_flush_succeeded":            true,
			"missing_get_is_null":              missGet["checkpoint"] == nil,
			"missing_reconcile_rejected":       recRejected,
			"missing_reconcile_error_contains": recContains,
		}

	case kind == "http_server_socket":
		httpSocket, err = httpSocketResults(client, asMap(testCase["socket"]))
		if err != nil {
			return nil, err
		}

	case kind == "otel_exporter_preset_resolution":
		contexts := asSlice(testCase["otel_lifecycle_contexts"])

		metricsRes, err := invoke(client, "metrics.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		metricsH := asString(metricsRes["handle"])
		for _, rawEntry := range contexts {
			entry := asMap(rawEntry)
			request := map[string]any{
				"phase": entry["metrics_phase"], "context": entry["context"],
			}
			if _, err := invoke(client, "metrics.on_lifecycle", map[string]any{
				"handle": metricsH, "request": request,
			}); err != nil {
				return nil, err
			}
		}
		snap, err := invoke(client, "metrics.snapshot", map[string]any{"handle": metricsH})
		if err != nil {
			return nil, err
		}
		otelMetricsSnapshot = snap
		if _, err := invoke(client, "handle.close", map[string]any{"handle": metricsH}); err != nil {
			return nil, err
		}

		directRes, err := invoke(client, "metrics.create", map[string]any{})
		if err != nil {
			return nil, err
		}
		directH := asString(directRes["handle"])
		if _, err := invoke(client, "metrics.record_call", map[string]any{"handle": directH, "entity_type": "model", "duration_ms": 125}); err != nil {
			return nil, err
		}
		if _, err := invoke(client, "metrics.record_call", map[string]any{"handle": directH, "entity_type": "tool", "duration_ms": 21}); err != nil {
			return nil, err
		}
		if _, err := invoke(client, "metrics.record_error", map[string]any{"handle": directH}); err != nil {
			return nil, err
		}
		directSnap, err := invoke(client, "metrics.snapshot", map[string]any{"handle": directH})
		if err != nil {
			return nil, err
		}
		otelDirectMetricsSnapshot = directSnap
		if _, err := invoke(client, "handle.close", map[string]any{"handle": directH}); err != nil {
			return nil, err
		}
		_, closedSnapErr := invoke(client, "metrics.snapshot", map[string]any{"handle": directH})
		otelDirectMetricsClosedRejected = closedSnapErr != nil

	case kind == "model_decisions_api":
		req := map[string]any{
			"provider":  testCase["provider"],
			"model":     testCase["model"],
			"base_url":  mockURL,
			"api_key":   "conformance-test-key",
			"text":      testCase["input"],
			"questions": testCase["questions"],
		}
		if t, exists := testCase["timeout"]; exists && t != nil {
			req["timeout"] = t
		}
		if ra, exists := testCase["retry_attempts"]; exists && ra != nil {
			req["retry_attempts"] = ra
		}
		decisions := newDecisionsClient(client)
		resp, decErr := decisions.Decide(req)
		if decErr != nil {
			failed = true
			errorMessage = decErr.Error()
		} else {
			decisionResults = map[string]any{
				"model":         resp["model"],
				"provider":      resp["provider"],
				"answers":       resp["answers"],
				"input_tokens":  resp["input_tokens"],
				"output_tokens": resp["output_tokens"],
			}
		}

	case kind == "provider_streaming":
		_, runErr := callAgentSDK(client, agentReq, agentTools, true, hasPolicy, hasLifecycle, isHostModel, state)
		if runErr != nil {
			failed = true
			errorMessage = runErr.Error()
			state.mu.Lock()
			if len(state.streamSummary) > 0 {
				ss := make([]any, len(state.streamSummary))
				copy(ss, state.streamSummary)
				streamSummary = ss
			}
			state.mu.Unlock()
		} else {
			state.mu.Lock()
			ss := make([]any, len(state.streamSummary))
			copy(ss, state.streamSummary)
			streamSummary = ss
			if state.streamedContent != nil {
				cp := *state.streamedContent
				streamedContent = &cp
			}
			streamMetrics = state.streamMetrics
			state.mu.Unlock()
		}

	case kind == "implicit_context":
		req1 := cloneMap(agentReq)
		req2 := cloneMap(agentReq)
		secPrompt := asString(testCase["second_prompt"])
		if secPrompt == "" {
			secPrompt = "Read the shared value."
		}
		req2["user_prompt"] = secPrompt
		first, firstErr := callAgentSDK(client, req1, agentTools, false, hasPolicy, hasLifecycle, isHostModel, state)
		if firstErr != nil {
			failed = true
			errorMessage = firstErr.Error()
		} else {
			if sharedContextHandle != "" {
				cpRes, err := invoke(client, "context.prompt", map[string]any{"handle": sharedContextHandle})
				if err != nil {
					return nil, err
				}
				cp := asString(cpRes["prompt"])
				var cb *string
				if cp != "" {
					cb = &cp
				}
				sp2, err := assembleAgentPrompt(client, baseInstructions, promptSubagents, cb)
				if err != nil {
					return nil, err
				}
				req2["instructions"] = sp2
			}
			second, secErr := callAgentSDK(client, req2, agentTools, false, hasPolicy, hasLifecycle, isHostModel, state)
			if secErr != nil {
				failed = true
				errorMessage = secErr.Error()
			} else {
				implicitContextResults = map[string]any{
					"first_content":     first["content"],
					"second_content":    second["content"],
					"first_tool_calls":  first["tool_calls_count"],
					"second_tool_calls": second["tool_calls_count"],
				}
				result = second
			}
		}

	default:
		runReq := cloneMap(agentReq)
		if kind == "agent_trace_context" {
			runReq["trace_context"] = testCase["trace_context"]
		}
		var res map[string]any
		var runErr error
		if simpleHasDefinition(testCase) {
			// The simple API: Agent(agent_definition).run(user_prompt) through the public surface, against the mock.
			res, runErr = simpleBaseRun(testCase, modelValue)
		} else {
			res, runErr = callAgentSDK(client, runReq, agentTools, false, hasPolicy, hasLifecycle, isHostModel, state)
		}
		if runErr != nil {
			failed = true
			errorMessage = runErr.Error()
			raisedRunErr = runErr
		} else {
			if kind == "agent_trace_context" {
				tp := asString(asMap(testCase["trace_context"])["traceparent"])
				parts := strings.Split(tp, "-")
				traceID := ""
				if len(parts) > 1 {
					traceID = parts[1]
				}
				spanRes, err := invoke(client, "persistence.span.list", map[string]any{"handle": agentTraceHandle, "trace_id": traceID})
				if err != nil {
					return nil, err
				}
				spans := asSlice(spanRes["spans"])
				var rootParent any
				rootCount := 0
				modelCount := 0
				for _, item := range spans {
					s := asMap(item)
					et := asString(s["entity_type"])
					if et == "agent_run" {
						if rootCount == 0 {
							rootParent = s["parent_span_id"]
						}
						rootCount++
					}
					if et == "model" {
						modelCount++
					}
				}
				tr := map[string]any{
					"trace_id":            traceID,
					"root_parent_span_id": rootParent,
					"root_span_count":     rootCount,
					"model_span_count":    modelCount,
				}
				if opts := asMap(testCase["agent_options"]); opts != nil {
					if sid := asString(opts["session_id"]); sid != "" {
						sessRes, err := invoke(client, "persistence.session.get_messages", map[string]any{"handle": agentTraceHandle, "session_id": sid})
						if err != nil {
							return nil, err
						}
						msgs := asSlice(sessRes["messages"])
						roles := make([]any, 0, len(msgs))
						var userContent, assistantContent any
						for _, mRaw := range msgs {
							m := asMap(mRaw)
							role := asString(m["role"])
							roles = append(roles, m["role"])
							if role == "user" && userContent == nil {
								userContent = m["content"]
							}
							if role == "assistant" && assistantContent == nil {
								assistantContent = m["content"]
							}
						}
						tr["session_message_roles"] = roles
						tr["session_user_content"] = userContent
						tr["session_assistant_content"] = assistantContent
					}
				}
				traceContextResults = tr
				if agentTraceStore != nil && agentTraceConnector != nil {
					initialAt, updatedAt, staleAt := 1.0, 2.0, 3.0
					if _, err := invoke(client, "persistence.snapshot.save", map[string]any{"handle": agentTraceHandle, "snapshot_id": "connector-cas", "payload": map[string]any{"value": 1}, "updated_at": initialAt}); err != nil {
						return nil, err
					}
					// The resume claims have no Persistence method: they run as operations on the store's handle.
					approvalClaimed, err := callOn[types.PersistenceSnapshotClaimResumeResponse]("persistence.snapshot.claim_resume", agentTraceHandle, types.PersistenceSnapshotClaimResumeRequest{SnapshotID: "connector-cas", ExpectedRevision: 1, ClaimToken: "connector-owner"})
					if err != nil {
						return nil, err
					}
					first, err := callOn[types.PersistenceSnapshotSaveClaimedResponse]("persistence.snapshot.save_claimed", agentTraceHandle, types.PersistenceSnapshotSaveClaimedRequest{SnapshotID: "connector-cas", ExpectedRevision: 1, ClaimToken: "connector-owner", Payload: new(any(map[string]any{"value": 2})), UpdatedAt: new(updatedAt)})
					if err != nil {
						return nil, err
					}
					stale, err := callOn[types.PersistenceSnapshotSaveClaimedResponse]("persistence.snapshot.save_claimed", agentTraceHandle, types.PersistenceSnapshotSaveClaimedRequest{SnapshotID: "connector-cas", ExpectedRevision: 1, ClaimToken: "stale-owner", Payload: new(any(map[string]any{"value": 3})), UpdatedAt: new(staleAt)})
					if err != nil {
						return nil, err
					}
					approvalDuplicate, err := callOn[types.PersistenceSnapshotClaimResumeResponse]("persistence.snapshot.claim_resume", agentTraceHandle, types.PersistenceSnapshotClaimResumeRequest{SnapshotID: "connector-cas", ExpectedRevision: 2, ClaimToken: "approval-duplicate"})
					if err != nil {
						return nil, err
					}
					approvalFinished, err := callOn[types.PersistenceSnapshotFinishResumeResponse]("persistence.snapshot.finish_resume", agentTraceHandle, types.PersistenceSnapshotFinishResumeRequest{SnapshotID: "connector-cas", ClaimToken: "connector-owner", Status: types.ResumeFinishStatusCompleted})
					if err != nil {
						return nil, err
					}
					traceRows, err := invoke(client, "persistence.trace.list", map[string]any{"handle": agentTraceHandle, "limit": 100})
					if err != nil {
						return nil, err
					}
					spanRows, err := invoke(client, "persistence.span.list", map[string]any{"handle": agentTraceHandle, "trace_id": traceID})
					if err != nil {
						return nil, err
					}
					sessionID := asString(asMap(testCase["agent_options"])["session_id"])
					messageRows, err := invoke(client, "persistence.session.get_messages", map[string]any{"handle": agentTraceHandle, "session_id": sessionID})
					if err != nil {
						return nil, err
					}
					storageConnectorResults = map[string]any{
						"trace_count": len(asSlice(traceRows["traces"])), "span_count": len(asSlice(spanRows["spans"])), "session_message_count": len(asSlice(messageRows["messages"])),
						"snapshot_first_claim_saved": first.Saved, "snapshot_stale_claim_rejected": !stale.Saved,
						"approval_resume_claimed": approvalClaimed.Claimed, "approval_resume_duplicate_rejected": !approvalDuplicate.Claimed,
						"approval_resume_finished": approvalFinished.Finished,
					}
					runID := asString(asMap(testCase["agent_options"])["checkpoint_run_id"])
					checkpoint, checkpointPresent, _ := agentTraceConnector.Get("runner_checkpoints", runID)
					checkpointDigestRejected := false
					if checkpointPresent {
						checkpoint["state_sha256"] = strings.Repeat("0", 64)
						_ = agentTraceConnector.Put("runner_checkpoints", runID, checkpoint)
						_, checkpointErr := invoke(client, "runner.checkpoint.get", map[string]any{"handle": agentTraceHandle, "run_id": runID})
						checkpointDigestRejected = checkpointErr != nil
					}
					if _, err := invoke(client, "handle.close", map[string]any{"handle": agentTraceHandle}); err != nil {
						return nil, err
					}
					_, postCloseErr := invoke(client, "persistence.trace.list", map[string]any{"handle": agentTraceHandle, "limit": 10})
					storageConnectorResults.(map[string]any)["checkpoint_present"] = checkpointPresent
					storageConnectorResults.(map[string]any)["checkpoint_digest_rejected"] = checkpointDigestRejected
					storageConnectorResults.(map[string]any)["post_close_rejected"] = postCloseErr != nil
				}
			}
			result = res
		}
	}

	if kind == "context_result_publication" && !failed && sharedContextHandle != "" {
		got, err := invoke(client, "context.get", map[string]any{"handle": sharedContextHandle, "key": "echo"})
		if err != nil {
			return nil, err
		}
		entry := asMap(got["entry"])
		contextResultPublication = map[string]any{
			"value":  entry["value"],
			"author": entry["author"],
		}
	}

	sec, err := runConformanceSections(client, testCase, kind, mockURL, planningHandle, portableMemoryHandle, durableMemoryPersistence, skillCatalogHandle, isHostModel, state, &tempDirs)
	if err != nil {
		return nil, err
	}

	var finalContent any
	if streamedContent != nil {
		finalContent = *streamedContent
	} else if result != nil {
		finalContent = result["content"]
	}

	state.mu.Lock()
	var toolArgsOut any
	if kind == "tool_metadata_batch" {
		cp := make([]string, len(state.toolMetadataArguments))
		copy(cp, state.toolMetadataArguments)
		sort.Strings(cp)
		arr := make([]any, len(cp))
		for i, v := range cp {
			arr[i] = v
		}
		toolArgsOut = arr
	} else {
		arr := make([]any, len(state.toolArguments))
		copy(arr, state.toolArguments)
		toolArgsOut = arr
	}
	toolMetaMax := state.toolMetadataMaxActive
	eventsOut := make([]any, len(state.events))
	for i, ev := range state.events {
		eventsOut[i] = ev
	}
	state.mu.Unlock()

	var toolCallsOut any = 0
	if icMap := asMap(implicitContextResults); icMap != nil {
		fc, _ := asInt64(icMap["first_tool_calls"])
		sc, _ := asInt64(icMap["second_tool_calls"])
		toolCallsOut = fc + sc
	} else if result != nil {
		if tc, exists := result["tool_calls_count"]; exists && tc != nil {
			toolCallsOut = tc
		}
	}

	var hostSubagentResultsOut any
	state.mu.Lock()
	if state.hostSubagentResults != nil {
		hostSubagentResultsOut = state.hostSubagentResults
	}
	state.mu.Unlock()

	var toolMetadataResults any
	if kind == "tool_metadata_batch" {
		toolMetadataResults = map[string]any{"max_active_calls": toolMetaMax}
	}
	var toolErrorResultsOut any
	if kind == "tool_errors" {
		toolErrorResultsOut = toolErrorResults(raisedRunErr, state.toolError)
	}

	metricSrc := streamMetrics
	if metricSrc == nil {
		metricSrc = result
	}
	metricOrZero := func(key string) any {
		if metricSrc != nil {
			if val, exists := metricSrc[key]; exists && val != nil {
				return val
			}
		}
		return 0
	}
	var verification any
	if metricSrc != nil {
		verification = metricSrc["verification"]
	}
	// The run result's trace id (Rust's default tr_ id when the case sets none).
	traceID := metricSrc["trace_id"]
	if result != nil && result["trace_id"] != nil {
		traceID = result["trace_id"]
	}
	operationSequenceResults, err := runOperationSequence(client, testCase)
	if err != nil {
		return nil, err
	}
	abi, err := invoke(client, "abi.schema", map[string]any{})
	if err != nil {
		return nil, err
	}

	output := map[string]any{
		"content":                             finalContent,
		"trace_id":                            traceID,
		"stream_summary":                      streamSummary,
		"error":                               failed,
		"error_message":                       errorMessage,
		"events":                              eventsOut,
		"tool_arguments":                      toolArgsOut,
		"tool_calls":                          toolCallsOut,
		"implicit_context_results":            implicitContextResults,
		"trace_context_results":               traceContextResults,
		"storage_connector_results":           storageConnectorResults,
		"checkpoint_results":                  checkpointResults,
		"tool_metadata_results":               toolMetadataResults,
		"tool_error_results":                  toolErrorResultsOut,
		"prompt_tokens":                       metricOrZero("prompt_tokens"),
		"completion_tokens":                   metricOrZero("completion_tokens"),
		"total_tokens":                        metricOrZero("total_tokens"),
		"total_cost_usd":                      metricOrZero("total_cost_usd"),
		"state":                               sec.stateVal,
		"durable_state_results":               sec.durableStateResults,
		"context_result_publication":          contextResultPublication,
		"decision_results":                    decisionResults,
		"otel_metrics_snapshot":               otelMetricsSnapshot,
		"otel_direct_metrics_snapshot":        otelDirectMetricsSnapshot,
		"otel_direct_metrics_closed_rejected": otelDirectMetricsClosedRejected,
		"document_results":                    sec.documentResults,
		"sandbox_web_results":                 sec.sandboxWebResults,
		"sandbox_kernel_isolation_results":    sec.sandboxKernelIsolationResults,
		"protocol_results":                    sec.protocolResults,
		"protocol_event_probes":               sec.protocolEventProbes,
		"skill_results":                       sec.skillResults,
		"skill_bundle_results":                sec.skillBundleResults,
		"skill_limit_results":                 sec.skillLimitResults,
		"prompt_results":                      sec.promptResults,
		"data_plane_results":                  sec.dataPlaneResults,
		"portable_helper_results":             sec.portableHelperResults,
		"operation_sequence_results":          operationSequenceResults,
		"abi_validation_probe_results":        sec.abiValidationProbeResults,
		"security_results":                    sec.securityResults,
		"plan_results":                        sec.planResults,
		"memory_results":                      sec.memoryResults,
		"event_results":                       sec.eventResults,
		"mailbox_a2a_limit_results":           sec.mailboxA2ALimitResults,
		"workflow_results":                    sec.workflowResults,
		"evaluation_results":                  sec.evaluationResults,
		"persistence_results":                 sec.persistenceResults,
		"persistence_limit_results":           sec.persistenceLimitResults,
		"http_server_policy_results":          sec.httpServerPolicyResults,
		"http_socket_results":                 httpSocket,
		"host_model_results":                  sec.hostModelResults,
		"host_subagent_results":               hostSubagentResultsOut,
		"model_config_errors":                 modelConfigErrors,
		"verification":                        verification,
		"abi":                                 abi,
	}
	for key, value := range uErrorResults(client, kind, testCase) {
		output[key] = value
	}
	for key, value := range leftoverResults(client, kind) {
		output[key] = value
	}
	for key, value := range simpleKindResults(client, testCase) {
		output[key] = value
	}
	return output, nil
}

func main() {
	out, err := runCase()
	if err != nil {
		fmt.Fprintf(os.Stderr, "Go conformance runner failed: %v\n", err)
		os.Exit(1)
	}
	if out == nil {
		return
	}
	encoded, err := encodeJSON(out)
	if err != nil {
		fmt.Fprintf(os.Stderr, "Go conformance runner encode failed: %v\n", err)
		os.Exit(1)
	}
	fmt.Println(encoded)
}

// numberKinds is each number of a tool's arguments as the kind the SDK gave the host: "integer" or "float".
func numberKinds(value any) any {
	switch typed := value.(type) {
	case map[string]any:
		kinds := map[string]any{}
		for key, item := range typed {
			kinds[key] = numberKinds(item)
		}
		return kinds
	case []any:
		kinds := make([]any, len(typed))
		for index, item := range typed {
			kinds[index] = numberKinds(item)
		}
		return kinds
	case int64:
		return fmt.Sprintf("integer:%d", typed)
	case *big.Int:
		return "integer:" + typed.String()
	case float64:
		return "float"
	}
	return value
}

// joinedString is a string, or a list of strings put together (so that one can name an earlier answer).
func joinedString(value any) string {
	parts, isList := value.([]any)
	if !isList {
		return asString(value)
	}
	joined := ""
	for _, part := range parts {
		joined += asString(part)
	}
	return joined
}
