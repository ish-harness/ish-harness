package main

// leftovers.go: the Go runner's probes of the leftover agent surface (agent-callable workflows, the agent's resume claim
// and reconciliation, a stream with a host policy, the agent SSE stream and the per-run history). Each returns the
// `<kind>_results` value of its case kind, through the generated SDK's public API only, with the scripts and payloads
// of the Rust runner's probes (sdks/conformance/rust/src/leftovers.rs).

import (
	"context"
	"encoding/json"
	"errors"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// script is a scripted host model (its responses in order, then "done") and host functions that answer
// "<name>:ok", recording what they saw.
type script struct {
	mu        sync.Mutex
	responses []map[string]any
	requests  []map[string]any
	calls     []any
}

func newScript(responses ...map[string]any) *script { return &script{responses: responses} }

func (s *script) model(_ context.Context, request map[string]any) (map[string]any, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.requests = append(s.requests, request)
	if len(s.responses) == 0 {
		return map[string]any{"content": "done"}, nil
	}
	next := s.responses[0]
	s.responses = s.responses[1:]
	return next, nil
}

func (s *script) tool(name, description string) ish.Tool {
	return ish.Tool{
		Name: name, Description: &description,
		Parameters: map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}},
		Execute: ish.ToolFunc(func(_ context.Context, arguments map[string]any) (any, error) {
			s.mu.Lock()
			s.calls = append(s.calls, map[string]any{"name": name, "arguments": arguments})
			s.mu.Unlock()
			return name + ":ok", nil
		}),
	}
}

func (s *script) firstRequest() map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.requests) == 0 {
		return nil
	}
	return s.requests[0]
}

func toolCall(name string, arguments map[string]any) map[string]any {
	return map[string]any{"tool_calls": []any{map[string]any{"id": "call_1", "name": name, "arguments": arguments}}}
}

func content(out *ish.AgentRunResponse) any {
	if out == nil {
		return nil
	}
	return out.Content
}

func rustMessage(err error) any {
	var ishErr *ish.Error
	if errors.As(err, &ishErr) {
		return ishErr.Error()
	}
	if err != nil {
		return err.Error()
	}
	return nil
}

// agentWorkflows: an agent with tool lookup and workflow publish; the model calls the workflow, and a metrics observer
// of after_tool events counts the call by entity type.
func agentWorkflows(c *ish.Client) any {
	metrics, err := ish.NewMetricsInterceptor(c)
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	defer metrics.Close()
	observer, err := metrics.Observer(ish.MetricsObserverRequest{Events: []ish.MetricsObserverRequestEventsItem{ish.MetricsObserverRequestEventsItemAfterTool}})
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	s := newScript(toolCall("publish", map[string]any{"value": "q3"}), map[string]any{"content": "published"})
	prompt := "publish the report"
	ag6 := ish.NewAgent(c, ish.AgentRequest{})
	out, runErr := ag6.Run(context.Background(), defaults(c, ag6, ish.AgentRequest{
		UserPrompt: &prompt, LifecycleObservers: []ish.LifecycleObserver{observer},
		Tools:         []ish.Tool{s.tool("lookup", "Look a value up")},
		Workflows:     []ish.Tool{s.tool("publish", "Publish a report")},
		ModelProvider: mapModel(s.model),
	}))
	calls, _ := metrics.CallCounts()
	names := []any{}
	for _, t := range asSlice(s.firstRequest()["tools"]) {
		tool := asMap(t)
		if fn := asMap(tool["function"]); fn != nil && fn["name"] != nil {
			names = append(names, fn["name"])
		} else {
			names = append(names, tool["name"])
		}
	}
	dup := newScript()
	goPrompt := "go"
	ag5 := ish.NewAgent(c, ish.AgentRequest{})
	_, dupErr := ag5.Run(context.Background(), defaults(c, ag5, ish.AgentRequest{
		UserPrompt:    &goPrompt,
		Tools:         []ish.Tool{dup.tool("publish", "a tool")},
		Workflows:     []ish.Tool{dup.tool("publish", "a workflow")},
		ModelProvider: mapModel(dup.model),
	}))
	result := map[string]any{"content": content(out), "model_tool_names": names, "workflow_calls": s.calls,
		"lifecycle_calls": calls, "duplicate_name_error": rustMessage(dupErr)}
	if runErr != nil {
		result["error"] = runErr.Error()
	}
	return result
}

// agentResumeClaim: the agent's resume claim and reconciliation on its persistence store.
func agentResumeClaim(c *ish.Client) any {
	mode := ish.PersistenceCreateRequestModeMemory
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Mode: &mode})
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	defer store.Close()
	snapshot := "snap_claim"
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: &snapshot, Payload: map[string]any{
		"snapshot_id": "snap_claim", "trace_id": "tr_claim", "status": "pending_approval", "step_index": 0,
		"history_json": "[]", "pending_actions_json": `[{"id":"call_1","name":"write","arguments":{}}]`}}); err != nil {
		return map[string]any{"error": err.Error()}
	}
	agent := ish.NewAgent(c, ish.AgentRequest{PersistenceHandle: &store.Handle})
	status := func(claim *ish.PersistenceSnapshotGetResumeClaimResponseClaim) any {
		if claim == nil {
			return nil
		}
		return claim.Status
	}
	before, _ := agent.GetResumeClaim(snapshot)
	session, err := c.ApprovalResumeSessionBegin(ish.ApprovalResumeSessionBeginRequest{PersistenceHandle: store.Handle, SnapshotId: ref(snapshot)})
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	_, _ = c.HandleClose(ish.HandleCloseRequest{Handle: ref(session.Handle)}) // the process stopped mid-resume
	during, _ := agent.GetResumeClaim(snapshot)
	retry := true
	reconciled, _ := agent.ReconcileResume(snapshot, "retry", true, &retry)
	after, _ := agent.GetResumeClaim(snapshot)
	missing, _ := agent.ReconcileResume("snap_missing", "completed", true, nil)
	var claimBefore any
	if before != nil {
		claimBefore = before
	}
	var unknownResolutionCode any
	if _, err := agent.ReconcileResume(snapshot, "bogus", true, nil); err != nil {
		unknownResolutionCode = errorCode(err)
	}
	return map[string]any{"claim_before": claimBefore, "claim_during_status": status(during), "reconciled": reconciled,
		"claim_after_status": status(after), "missing_reconciled": missing, "unknown_resolution_code": unknownResolutionCode}
}

// agentStreamPolicy: a streamed run (Client.StreamWithPolicy) whose host policy sanitizes a literal tool argument.
func agentStreamPolicy(c *ish.Client) any {
	s := newScript(toolCall("echo", map[string]any{"value": "password=hunter2"}), map[string]any{"content": "done"})
	var mu sync.Mutex
	actions := map[string]bool{}
	policy := func(request map[string]any) (any, error) {
		action := asString(request["action"])
		mu.Lock()
		actions[action] = true
		mu.Unlock()
		if action == "sanitize" {
			payload := asString(request["payload"])
			return map[string]any{"allowed": true,
				"sanitized_payload": strings.ReplaceAll(payload, "password=hunter2", "password=[REDACTED_PASSWORD]")}, nil
		}
		return true, nil
	}
	prompt, sanitize := "go", true
	events := []any{}
	out, err := c.StreamWithPolicy(context.Background(), ish.AgentRequest{
		UserPrompt: &prompt, SanitizeLiteralArguments: &sanitize,
		Tools:         []ish.Tool{s.tool("echo", "Echo a value")},
		ModelProvider: mapModel(s.model),
	}, ish.EventFunc(func(event ish.StreamEvent) error {
		events = append(events, event.EventType)
		return nil
	}), ish.PolicyDecisionFunc(policy))
	arguments := []any{}
	for _, call := range s.calls {
		arguments = append(arguments, asMap(asMap(call)["arguments"])["value"])
	}
	seen := []string{}
	for action := range actions {
		seen = append(seen, action)
	}
	sort.Strings(seen)
	result := map[string]any{"content": content(out), "tool_arguments": arguments, "policy_actions": seen, "event_types": events}
	if err != nil {
		result["error"] = err.Error()
	}
	return result
}

// frameEvent is the event name of a well-formed SSE frame (the data's event repeats the name and the data carries
// data), or nil.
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

// agentSSE: the SSE frames of an agent stream; Go has one form (Agent.StreamSSE), used twice.
func agentSSE(c *ish.Client) any {
	var failed error
	frames := func() []any {
		s := newScript(toolCall("echo", map[string]any{"value": "x"}), map[string]any{"content": "done"})
		prompt := "go"
		names := []any{}
		ag4 := ish.NewAgent(c, ish.AgentRequest{})
		_, err := ag4.StreamSseTo(context.Background(), defaults(c, ag4, ish.AgentRequest{
			UserPrompt:    &prompt,
			Tools:         []ish.Tool{s.tool("echo", "Echo a value")},
			ModelProvider: mapModel(s.model),
		}), ish.FrameFunc(func(frame string) error {
			names = append(names, frameEvent(frame))
			return nil
		}))
		failed = errors.Join(failed, err)
		return names
	}
	first, second := frames(), frames()
	if failed != nil {
		return map[string]any{"error": failed.Error()}
	}
	events, wellFormed := []any{}, true
	for _, name := range first {
		if name == nil {
			wellFormed = false
			continue
		}
		events = append(events, name)
	}
	a, _ := json.Marshal(first)
	b, _ := json.Marshal(second)
	return map[string]any{"frame_events": events, "frames_well_formed": wellFormed, "sync_equals_async": string(a) == string(b)}
}

// agentSSEForms: every stream form of the Go agent and its SSE form (Stream/StreamSSE push, StreamEvents/StreamSSEEvents
// pull); the frames' events against the stream's.
func agentSSEForms(c *ish.Client) any {
	request := func() (ish.AgentRequest, *script) {
		s := newScript(toolCall("echo", map[string]any{"value": "x"}), map[string]any{"content": "done"})
		prompt := "go"
		return ish.AgentRequest{UserPrompt: &prompt,
			Tools: []ish.Tool{s.tool("echo", "Echo a value")}, ModelProvider: mapModel(s.model)}, s
	}
	ctx, agent := context.Background(), ish.NewAgent(c, ish.AgentRequest{})
	pushEvents, pullEvents := []any{}, []any{}
	r, _ := request()
	_, pushErr := agent.StreamTo(ctx, defaults(c, agent, r), ish.EventFunc(func(event ish.StreamEvent) error {
		pushEvents = append(pushEvents, event.EventType)
		return nil
	}))
	r, _ = request()
	pull := agent.Stream(ctx, defaults(c, agent, r))
	for event := range pull.All() {
		pullEvents = append(pullEvents, event.EventType)
	}
	pushFrames, pullFrames := []any{}, []any{}
	r, _ = request()
	_, pushSseErr := agent.StreamSseTo(ctx, defaults(c, agent, r), ish.FrameFunc(func(frame string) error {
		pushFrames = append(pushFrames, frameEvent(frame))
		return nil
	}))
	r, _ = request()
	pullSse := agent.StreamSse(ctx, defaults(c, agent, r))
	for frame := range pullSse.All() {
		pullFrames = append(pullFrames, frameEvent(frame))
	}
	if err := errors.Join(pushErr, pull.Err(), pushSseErr, pullSse.Err()); err != nil {
		return map[string]any{"error": err.Error()}
	}
	same := func(a, b []any) bool {
		x, _ := json.Marshal(a)
		y, _ := json.Marshal(b)
		return string(x) == string(y)
	}
	return map[string]any{"frame_events": pushFrames, "every_stream_form_has_an_sse_form": true,
		"sse_forms_agree":                same(pushFrames, pullFrames),
		"sse_frames_match_stream_events": same(pushFrames, pushEvents) && same(pullFrames, pullEvents)}
}

// agentHistory: a run given an earlier exchange as its per-run History; what the model first sees, without the system
// prompt.
func agentHistory(c *ish.Client) any {
	s := newScript(map[string]any{"content": "continued"})
	prompt, question, answer := "and now?", "earlier question", "earlier answer"
	ag3 := ish.NewAgent(c, ish.AgentRequest{})
	out, err := ag3.Run(context.Background(), defaults(c, ag3, ish.AgentRequest{
		UserPrompt: &prompt, History: []ish.ChatMessage{
			{Role: ref("user"), Content: &question}, {Role: ref("assistant"), Content: &answer}},
		ModelProvider: mapModel(s.model),
	}))
	seen := []any{}
	for _, m := range asSlice(s.firstRequest()["messages"]) {
		message := asMap(m)
		if message["role"] != "system" {
			seen = append(seen, map[string]any{"role": message["role"], "content": message["content"]})
		}
	}
	result := map[string]any{"content": content(out), "model_saw": seen}
	if err != nil {
		result["error"] = err.Error()
	}
	return result
}

// callForms are the canonical names of the agent calls every SDK has in a blocking and an asynchronous form.
var callForms = []string{"run", "run_async", "stream", "stream_async", "stream_sse", "stream_sse_async",
	"run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"}

// callForm is the outcome of one form of an agent call: a run's content, a stream's event types, an SSE stream's frame
// events.
func callForm(c *ish.Client, form string) (any, error) {
	s := newScript(toolCall("echo", map[string]any{"value": "x"}), map[string]any{"content": "done"})
	prompt := "go"
	r := ish.AgentRequest{UserPrompt: &prompt,
		Tools: []ish.Tool{s.tool("echo", "Echo a value")}, ModelProvider: mapModel(s.model)}
	ctx, agent := context.Background(), ish.NewAgent(c, ish.AgentRequest{})
	allow := func(map[string]any) (any, error) { return true, nil }
	var mu sync.Mutex
	items := []any{}
	onEvent := func(event ish.StreamEvent) error {
		mu.Lock()
		defer mu.Unlock()
		items = append(items, event.EventType)
		return nil
	}
	onFrame := func(frame string) error {
		mu.Lock()
		defer mu.Unlock()
		items = append(items, frameEvent(frame))
		return nil
	}
	var out *ish.AgentRunResponse
	var err error
	switch form {
	case "run":
		out, err = agent.Run(ctx, defaults(c, agent, r))
	case "run_async":
		out, err = agent.RunAsync(ctx, defaults(c, agent, r)).Wait()
	case "run_with_policy":
		out, err = c.RunWithPolicy(ctx, r, ish.PolicyDecisionFunc(allow))
	case "run_with_policy_async":
		out, err = c.RunWithPolicyAsync(ctx, r, ish.PolicyDecisionFunc(allow)).Wait()
	case "stream":
		_, err = agent.StreamTo(ctx, defaults(c, agent, r), ish.EventFunc(onEvent))
	case "stream_async":
		_, err = agent.StreamToAsync(ctx, defaults(c, agent, r), ish.EventFunc(onEvent)).Wait()
	case "stream_sse":
		_, err = agent.StreamSseTo(ctx, defaults(c, agent, r), ish.FrameFunc(onFrame))
	case "stream_sse_async":
		_, err = agent.StreamSseToAsync(ctx, defaults(c, agent, r), ish.FrameFunc(onFrame)).Wait()
	case "stream_with_policy":
		_, err = c.StreamWithPolicy(ctx, r, ish.EventFunc(onEvent), ish.PolicyDecisionFunc(allow))
	case "stream_with_policy_async":
		_, err = c.StreamWithPolicyAsync(ctx, r, ish.EventFunc(onEvent), ish.PolicyDecisionFunc(allow)).Wait()
	}
	if err != nil {
		return nil, errors.New(form + ": " + err.Error())
	}
	if strings.HasPrefix(form, "run") {
		return content(out), nil
	}
	return items, nil
}

// agentCallForms: every agent call in its blocking and its asynchronous form, and an asynchronous host tool, which a
// blocking run rejects with Rust's code and an asynchronous run awaits.
func agentCallForms(c *ish.Client) any {
	outcomes := []any{}
	for _, form := range callForms {
		outcome, err := callForm(c, form)
		if err != nil {
			// A failed form is the case's failure, not an outcome both forms of a pair could share.
			return map[string]any{"error": err.Error()}
		}
		outcomes = append(outcomes, outcome)
	}
	same := true
	for i := 0; i < len(outcomes); i += 2 {
		a, _ := json.Marshal(outcomes[i])
		b, _ := json.Marshal(outcomes[i+1])
		same = same && string(a) == string(b)
	}
	asyncRun := func(blocking bool) (*ish.AgentRunResponse, error) {
		s := newScript(toolCall("echo", map[string]any{"value": "x"}), map[string]any{"content": "done"})
		prompt := "go"
		echo := s.tool("echo", "Echo a value")
		execute := echo.Execute
		echo.Execute = ish.AsyncToolFunc(func(ctx context.Context, arguments map[string]any) *ish.Future[any] {
			return ish.Go(func() (any, error) {
				time.Sleep(20 * time.Millisecond) // still pending when the handler returns
				return execute.HandleTool(ctx, arguments).Wait()
			})
		})
		r := ish.AgentRequest{UserPrompt: &prompt, Tools: []ish.Tool{echo}, ModelProvider: mapModel(s.model)}
		if blocking {
			ag2 := ish.NewAgent(c, ish.AgentRequest{})
			return ag2.Run(context.Background(), defaults(c, ag2, r))
		}
		ag1 := ish.NewAgent(c, ish.AgentRequest{})
		return ag1.RunAsync(context.Background(), defaults(c, ag1, r)).Wait()
	}
	_, rejected := asyncRun(true)
	var code any
	var ishErr *ish.Error
	if errors.As(rejected, &ishErr) {
		code = ishErr.Code
	}
	awaited, _ := asyncRun(false)
	forms := []any{}
	for _, form := range callForms {
		forms = append(forms, form)
	}
	return map[string]any{"forms": forms, "content": outcomes[0], "event_types": outcomes[2], "sync_equals_async": same,
		"async_handler_in_sync_call": map[string]any{"code": code, "async_form_content": content(awaited)}}
}

// agentRegistrationForms: tools echo and lookup, workflow publish and portable subagent helper registered four ways
// (on the Agent and on the AgentRequest, one at a time and as lists); the sorted tool names the model first sees.
func agentRegistrationForms(c *ish.Client) any {
	names := func(object, form string) []any {
		s := newScript(map[string]any{"content": "done"})
		prompt, instructions := "go", "Help."
		tools := []ish.Tool{s.tool("echo", "Echo a value"), s.tool("lookup", "Look a value up")}
		workflows := []ish.Tool{s.tool("publish", "Publish a report")}
		helper, err := ish.NewSubagentDefinition("helper", map[string]any{"description": "Helps", "instructions": instructions})
		if err != nil {
			panic(err)
		}
		agent := ish.NewAgent(c, ish.AgentRequest{ModelProvider: mapModel(s.model)})
		r := ish.AgentRequest{UserPrompt: &prompt, ModelProvider: mapModel(s.model)}
		switch {
		case object == "agent" && form == "single":
			agent.AddTool(tools[0]).AddTool(tools[1]).AddWorkflow(workflows[0]).AddSubagent(helper)
		case object == "agent":
			agent.AddTools(tools).AddWorkflows(workflows).AddSubagents(helper)
		case form == "single":
			r.AddTool(tools[0]).AddTool(tools[1]).AddWorkflow(workflows[0]).AddSubagent(helper)
		default:
			r.AddTools(tools).AddWorkflows(workflows).AddSubagents(helper)
		}
		if object == "agent" {
			_, _ = agent.Run(context.Background(), prompt)
		} else {
			_, _ = c.Run(context.Background(), r)
		}
		found := []string{}
		for _, t := range asSlice(s.firstRequest()["tools"]) {
			tool := asMap(t)
			if fn := asMap(tool["function"]); fn != nil && fn["name"] != nil {
				found = append(found, fn["name"].(string))
			} else if name, ok := tool["name"].(string); ok {
				found = append(found, name)
			}
		}
		sort.Strings(found)
		out := []any{}
		for _, name := range found {
			out = append(out, name)
		}
		return out
	}
	var first []any
	equal := true
	for _, object := range []string{"agent", "request"} {
		for _, form := range []string{"single", "list"} {
			got := names(object, form)
			if first == nil {
				first = got
			}
			equal = equal && jsonEqual(first, got)
		}
	}
	return map[string]any{"objects": []any{"agent", "request"}, "forms": []any{"single", "list"},
		"model_tool_names": first, "all_equal": equal}
}

func jsonEqual(a, b any) bool {
	x, _ := json.Marshal(a)
	y, _ := json.Marshal(b)
	return string(x) == string(y)
}

// leftoverResults runs the probe of a leftover-surface case kind (nil for every other kind).
func leftoverResults(client *IshClient, kind string) map[string]any {
	probes := map[string]func(*ish.Client) any{
		"agent_workflows": agentWorkflows, "agent_resume_claim": agentResumeClaim,
		"agent_stream_policy": agentStreamPolicy, "agent_sse": agentSSE, "agent_sse_forms": agentSSEForms,
		"agent_history": agentHistory, "agent_call_forms": agentCallForms, "agent_registration_forms": agentRegistrationForms,
		"agent_stream_forms": agentStreamForms, "agent_policy_forms": agentPolicyForms,
		"host_handler_forms": hostHandlerForms, "callable_requirements": callableRequirements,
		"host_argument_checks": hostArgumentChecks,
	}
	out := map[string]any{}
	for name := range probes {
		out[name+"_results"] = nil
	}
	if probe, ok := probes[kind]; ok {
		out[kind+"_results"] = probe(client.c)
	}
	return out
}
