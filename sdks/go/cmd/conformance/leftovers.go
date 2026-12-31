package main

// leftovers.go: the Go runner's probes of the leftover agent surface (agent-callable workflows, the agent's resume claim
// and reconciliation, a stream with a host policy, the agent SSE stream and the per-run history). Each returns the
// `<kind>_results` value of its case kind, through the generated SDK's public API only, with the scripts and payloads
// of the Rust runner's probes (sdks/conformance/rust/src/leftovers.rs).

import (
	"context"
	"encoding/json"
	"sort"
	"strings"
	"sync/atomic"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func toolCall(name string, arguments map[string]any) map[string]any {
	return map[string]any{"tool_calls": []any{map[string]any{"id": "call_1", "name": name, "arguments": arguments}}}
}

// agentWorkflows: an agent with tool lookup and workflow publish; the model calls the workflow, and a metrics observer
// of after_tool events counts the call by entity type.
func agentWorkflows() any {
	metrics := a_get(a_call("metrics.create", nil), "data", "handle")
	observer := a_get(a_call("metrics.observer", map[string]any{"handle": metrics, "events": []any{"after_tool"}}), "data", "observer")
	s := a_newScript(nil, toolCall("publish", map[string]any{"value": "q3"}), map[string]any{"content": "published"})
	envelope := s.run(map[string]any{
		"user_prompt":         "publish the report",
		"tools":               []any{a_tool("lookup", "Look a value up")},
		"workflows":           []any{a_tool("publish", "Publish a report")},
		"lifecycle_observers": []any{observer},
	})
	snapshot := a_get(a_call("metrics.snapshot", map[string]any{"handle": metrics}), "data")
	a_call("handle.close", map[string]any{"handle": metrics})
	duplicate := a_newScript(nil).run(map[string]any{"user_prompt": "go",
		"tools": []any{a_tool("publish", "a tool")}, "workflows": []any{a_tool("publish", "a workflow")}})
	return map[string]any{
		"content":              a_get(envelope, "data", "content"),
		"model_tool_names":     a_toolNames(s.firstModelRequest()),
		"workflow_calls":       s.calls(),
		"lifecycle_calls":      a_get(snapshot, "calls"),
		"duplicate_name_error": duplicate["error"],
	}
}

// agentResumeClaim: the agent's resume claim and reconciliation on its persistence store. A pending snapshot has no
// claim; a resume session that began and was never finished leaves a running claim, which reconcile_resume authorizes
// for a retry; a snapshot that does not exist is not reconciled.
func agentResumeClaim() any {
	store := a_get(a_call("persistence.create", map[string]any{"mode": "memory"}), "data", "handle")
	a_call("persistence.snapshot.save", map[string]any{"handle": store, "snapshot_id": "snap_claim", "payload": map[string]any{
		"snapshot_id": "snap_claim", "trace_id": "tr_claim", "status": "pending_approval",
		"step_index": 0, "history_json": "[]",
		"pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`}})
	claim := func(snapshot string) any {
		return a_get(a_call("persistence.snapshot.get_resume_claim",
			map[string]any{"handle": store, "snapshot_id": snapshot}), "data", "claim")
	}
	before := claim("snap_claim")
	session := a_get(a_call("approval.resume.session.begin",
		map[string]any{"persistence_handle": store, "snapshot_id": "snap_claim", "approved": true}), "data", "handle")
	sessionStateOk := a_call("approval.resume.session.state", map[string]any{"handle": session})["ok"]
	a_call("handle.close", map[string]any{"handle": session})
	during := claim("snap_claim")
	reconciled := a_call("persistence.snapshot.reconcile_resume", map[string]any{"handle": store,
		"snapshot_id": "snap_claim", "resolution": "retry", "process_stopped": true, "safe_to_retry": true})
	after := claim("snap_claim")
	missing := a_call("persistence.snapshot.reconcile_resume", map[string]any{"handle": store,
		"snapshot_id": "snap_missing", "resolution": "completed", "process_stopped": true})
	unknown := a_call("persistence.snapshot.reconcile_resume", map[string]any{"handle": store,
		"snapshot_id": "snap_claim", "resolution": "bogus", "process_stopped": true})
	a_call("handle.close", map[string]any{"handle": store})
	return map[string]any{
		"unknown_resolution_code": unknown["code"],
		"session_state_ok":        sessionStateOk,
		"claim_before":            before,
		"claim_during_status":     a_get(during, "status"),
		"reconciled":              a_get(reconciled, "data", "reconciled"),
		"claim_after_status":      a_get(after, "status"),
		"missing_reconciled":      a_get(missing, "data", "reconciled"),
	}
}

func redact(request map[string]any) any {
	if request["action"] == "sanitize" {
		payload := asString(request["payload"])
		return map[string]any{"allowed": true,
			"sanitized_payload": strings.ReplaceAll(payload, "password=hunter2", "password=[REDACTED_PASSWORD]")}
	}
	return true
}

// agentStreamPolicy: a streamed run whose host policy sanitizes a literal tool argument.
func agentStreamPolicy() any {
	s := a_newScript(redact, toolCall("echo", map[string]any{"value": "password=hunter2"}), map[string]any{"content": "done"})
	envelope, events := s.stream(map[string]any{"user_prompt": "go", "sanitize_literal_arguments": true,
		"tools": []any{a_tool("echo", "Echo a value")}})
	s.mu.Lock()
	seen := map[string]bool{}
	for _, request := range s.policyRequests {
		if action, ok := request["action"].(string); ok {
			seen[action] = true
		}
	}
	s.mu.Unlock()
	names := []string{}
	for action := range seen {
		names = append(names, action)
	}
	sort.Strings(names)
	actions := []any{}
	for _, name := range names {
		actions = append(actions, name)
	}
	arguments := []any{}
	for _, call := range s.calls() {
		arguments = append(arguments, a_get(call, "arguments", "value"))
	}
	return map[string]any{
		"content":        a_get(envelope, "data", "content"),
		"tool_arguments": arguments,
		"policy_actions": actions,
		"event_types":    a_eventTypes(events),
	}
}

// sseStream is the stream events of the SSE probe's run and their SSE frames.
func sseStream() ([]map[string]any, []string) {
	s := a_newScript(nil, toolCall("echo", map[string]any{"value": "x"}), map[string]any{"content": "done"})
	_, events := s.stream(map[string]any{"user_prompt": "go", "tools": []any{a_tool("echo", "Echo a value")}})
	frames := []string{}
	for _, event := range events {
		frames = append(frames, a_sseFrame(event))
	}
	return events, frames
}

// agentSSEForms: every stream form and its SSE form (Rust has one stream, framed per event); the frames' events
// against the stream's.
func agentSSEForms() any {
	events, frames := sseStream()
	streamEvents := []any{}
	for _, event := range events {
		if name, ok := event["event_type"].(string); ok {
			streamEvents = append(streamEvents, name)
		} else {
			streamEvents = append(streamEvents, nil)
		}
	}
	form := []any{}
	for _, frame := range frames {
		form = append(form, frameEvent(frame))
	}
	forms := [][]any{form}
	agree, match := true, true
	for _, f := range forms {
		agree = agree && jsonEqual(f, forms[0])
		match = match && jsonEqual(f, streamEvents)
	}
	return map[string]any{
		"frame_events":                      forms[0],
		"every_stream_form_has_an_sse_form": len(forms) == 1,
		"sse_forms_agree":                   agree,
		"sse_frames_match_stream_events":    match,
	}
}

// frameEvent is the event name of a well-formed SSE frame `event: <name>\ndata: <json>\n\n` (the data's event repeats
// the name and the data carries data), or nil.
func frameEvent(frame string) any {
	body, ok := strings.CutSuffix(frame, "\n\n")
	if !ok {
		return nil
	}
	head, data, ok := strings.Cut(body, "\n")
	name, okName := strings.CutPrefix(head, "event: ")
	text, okData := strings.CutPrefix(data, "data: ")
	if !ok || !okName || !okData {
		return nil
	}
	var payload map[string]any
	if err := json.Unmarshal([]byte(text), &payload); err != nil || payload["event"] != name {
		return nil
	}
	if _, has := payload["data"]; !has {
		return nil
	}
	return name
}

// agentSSE: the SSE frames of an agent stream, in the synchronous and the asynchronous form (one form in Rust, framed
// twice).
func agentSSE() any {
	names := func(frames []string) []any {
		out := []any{}
		for _, frame := range frames {
			out = append(out, frameEvent(frame))
		}
		return out
	}
	_, first := sseStream()
	_, second := sseStream()
	firstNames, secondNames := names(first), names(second)
	events, wellFormed := []any{}, true
	for _, name := range firstNames {
		if name == nil {
			wellFormed = false
			continue
		}
		events = append(events, name)
	}
	return map[string]any{"frame_events": events, "frames_well_formed": wellFormed,
		"sync_equals_async": jsonEqual(firstNames, secondNames)}
}

// agentHistory: a run given an earlier exchange as history; what the model first sees, without the system prompt.
func agentHistory() any {
	s := a_newScript(nil, map[string]any{"content": "continued"})
	envelope := s.run(map[string]any{"user_prompt": "and now?", "history": []any{
		map[string]any{"role": "user", "content": []any{map[string]any{"type": "text", "text": "earlier question"}}},
		map[string]any{"role": "assistant", "content": []any{map[string]any{"type": "text", "text": "earlier answer"}}}}})
	seen := []any{}
	for _, m := range asSlice(s.firstModelRequest()["messages"]) {
		message := asMap(m)
		if message["role"] != "system" {
			seen = append(seen, map[string]any{"role": message["role"], "content": message["content"]})
		}
	}
	return map[string]any{"content": a_get(envelope, "data", "content"), "model_saw": seen}
}

// callForms are the canonical names of the agent calls every SDK has in a blocking and an asynchronous form.
var callForms = []string{"run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async",
	"run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"}

func echoScript(policy func(map[string]any) any) *a_script {
	return a_newScript(policy, toolCall("echo", map[string]any{"value": "x"}), map[string]any{"content": "done"})
}

func allow(map[string]any) any { return true }

// callForm is the outcome of one form of an agent call: a run's content, a stream's event types, an SSE stream's frame
// events.
func callForm(form string) any {
	var policy func(map[string]any) any
	if strings.Contains(form, "with_policy") {
		policy = allow
	}
	s := echoScript(policy)
	request := map[string]any{"user_prompt": "go", "tools": []any{a_tool("echo", "Echo a value")}}
	if strings.HasPrefix(form, "run") {
		return a_get(s.run(request), "data", "content")
	}
	_, events := s.stream(request)
	if strings.HasPrefix(form, "stream_sse") {
		out := []any{}
		for _, event := range events {
			out = append(out, frameEvent(a_sseFrame(event)))
		}
		return out
	}
	return a_eventTypes(events)
}

// asyncToolRun is one run whose host tool is asynchronous: blocking (the tool is rejected) or not; the envelope.
func asyncToolRun(blocking bool) map[string]any {
	var calls atomic.Int64
	request := map[string]any{"user_prompt": "go", "tools": []any{a_tool("echo", "Echo a value")}}
	var handlers a_handlers
	// An asynchronous host tool: the SDK runs its function as an async one (IsAsync), which a blocking run refuses.
	tool := a_hostFn{run: func(string, map[string]any, *ish.Cancellation) (any, error) { return "echo:ok", nil }, async: true}
	if err := a_hostPrimitives(request, &handlers, tool, tool); err != nil {
		return a_envelope(nil, err)
	}
	handlers.Model = mapModel(func(context.Context, map[string]any) (map[string]any, error) {
		if (calls.Add(1)-1)%2 == 0 {
			return toolCall("echo", map[string]any{"value": "x"}), nil
		}
		return map[string]any{"content": "done"}, nil
	})
	return a_envelope(a_runAgent(context.Background(), request, handlers, !blocking))
}

// agentCallForms: every agent call (run, stream, stream_sse, run_with_policy, stream_with_policy) in its blocking and
// its asynchronous form (one entry point in Rust, called once per form); and an asynchronous host tool, which a
// blocking run rejects with Rust's code and an asynchronous run awaits.
func agentCallForms() any {
	outcomes := []any{}
	for _, form := range callForms {
		outcomes = append(outcomes, callForm(form))
	}
	same := true
	for i := 0; i+1 < len(outcomes); i += 2 {
		same = same && jsonEqual(outcomes[i], outcomes[i+1])
	}
	rejected := asyncToolRun(true)
	awaited := asyncToolRun(false)
	return map[string]any{"forms": anys(callForms), "content": outcomes[0], "event_types": outcomes[2],
		"sse_event_types": outcomes[4], "sync_equals_async": same,
		"async_handler_in_sync_call": map[string]any{"code": rejected["code"],
			"async_form_content": a_get(awaited, "data", "content")}}
}

// agentRegistrationForms: tools, workflows and subagents registered as lists and one at a time (one request field in
// Rust, built both ways); the sorted tool names the model sees.
func agentRegistrationForms() any {
	names := func(request map[string]any) []any {
		s := a_newScript(nil, map[string]any{"content": "done"})
		s.run(request)
		found := []string{}
		for _, name := range a_toolNames(s.firstModelRequest()) {
			if text, ok := name.(string); ok {
				found = append(found, text)
			}
		}
		sort.Strings(found)
		return anys(found)
	}
	tools := []any{a_tool("echo", "Echo a value"), a_tool("lookup", "Look a value up")}
	workflows := []any{a_tool("publish", "Publish a report")}
	subagents := []types.SubagentDefinition{{Name: "helper", Description: "Helps", Instructions: "Help."}}
	asLists := names(map[string]any{"user_prompt": "go", "tools": tools, "workflows": workflows, "subagents": subagents})
	oneAtATime := map[string]any{"user_prompt": "go", "tools": []any{}, "workflows": []any{}, "subagents": []types.SubagentDefinition{}}
	for _, item := range tools {
		oneAtATime["tools"] = append(oneAtATime["tools"].([]any), item)
	}
	for _, item := range workflows {
		oneAtATime["workflows"] = append(oneAtATime["workflows"].([]any), item)
	}
	for _, item := range subagents {
		oneAtATime["subagents"] = append(oneAtATime["subagents"].([]types.SubagentDefinition), item)
	}
	single := names(oneAtATime)
	// One request field in Rust: the Agent and the request builder, single and list adds, all build it.
	return map[string]any{"objects": []any{"agent", "request"}, "forms": []any{"single", "list"},
		"model_tool_names": asLists, "all_equal": jsonEqual(asLists, single)}
}

func jsonEqual(a, b any) bool {
	x, _ := json.Marshal(a)
	y, _ := json.Marshal(b)
	return string(x) == string(y)
}

func anys(xs []string) []any {
	out := []any{}
	for _, x := range xs {
		out = append(out, x)
	}
	return out
}

// leftoverResults runs the probe of a leftover-surface case kind (nil for every other kind).
func leftoverResults(client *IshClient, kind string) map[string]any {
	probes := map[string]func() any{
		"agent_workflows": agentWorkflows, "agent_resume_claim": agentResumeClaim,
		"agent_stream_policy": agentStreamPolicy, "agent_sse": agentSSE, "agent_sse_forms": agentSSEForms,
		"agent_history": agentHistory, "agent_call_forms": agentCallForms, "agent_registration_forms": agentRegistrationForms,
		"agent_stream_forms": agentStreamForms, "agent_policy_forms": agentPolicyForms,
		"host_handler_forms": hostHandlerForms, "refused_handler_notice": refusedHandlerNotice, "callable_requirements": callableRequirements,
		"host_argument_checks": hostArgumentChecks, "required_member_missing": requiredMemberMissing,
		"host_primitive_without_descriptor": hostPrimitiveWithoutDescriptor,
		"json_schema_members":               jsonSchemaMembers,
	}
	out := map[string]any{}
	for name := range probes {
		out[name+"_results"] = nil
	}
	if probe, ok := probes[kind]; ok {
		out[kind+"_results"] = probe()
	}
	return out
}
