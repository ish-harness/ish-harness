package main

// session_functions.go: the case kind `session_functions`, an agent's own functions in its sessions, through the public surface of the
// SDK (Agent.StartSession, LoadSession, ServeHttp, ServeAcp). The member `session` of a case says what the agent has, what its model
// answers and how the session is driven; every runner reports the same observation.

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// sessionWait is the longest any wait takes before the case fails.
const sessionWait = 30 * time.Second

// sessionACPChild is set in the child process that serves the agent of a case over the Agent Client Protocol.
const sessionACPChild = "ISH_CONFORMANCE_ACP_CHILD"

// reached waits until the latch is closed, sessionWait at most.
func reached(latch <-chan struct{}, what string) error {
	select {
	case <-latch:
		return nil
	case <-time.After(sessionWait):
		return fmt.Errorf("%s never came", what)
	}
}

// observedAgent is the functions of one agent and what they saw.
type observedAgent struct {
	spec       map[string]any
	mu         sync.Mutex
	calls      []string
	events     []any
	policy     []any
	requests   []types.HostModelRequest
	started    chan struct{}
	cancelled  chan struct{}
	meeting    chan struct{}
	inMeetings int
}

func newObservedAgent(spec map[string]any) *observedAgent {
	return &observedAgent{spec: spec, calls: []string{}, events: []any{}, policy: []any{},
		started: make(chan struct{}), cancelled: make(chan struct{}), meeting: make(chan struct{})}
}

func (o *observedAgent) function(name, behaviour string) func(map[string]any, *ish.Cancellation) (any, error) {
	return func(arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
		given, ok := arguments["order"]
		if !ok {
			given = arguments["prompt"]
		}
		o.mu.Lock()
		o.calls = append(o.calls, fmt.Sprintf("%s %v", name, given))
		if behaviour == "meet" {
			if o.inMeetings++; o.inMeetings == 2 {
				close(o.meeting)
			}
		}
		o.mu.Unlock()
		switch behaviour {
		case "meet": // returns only while the other session's call is in flight too
			if err := reached(o.meeting, "the other call"); err != nil {
				return nil, err
			}
		case "wait_for_cancel":
			close(o.started)
			fired, err := cancellation.Wait(new(sessionWait.Seconds()))
			if err != nil {
				return nil, err
			}
			if fired {
				close(o.cancelled)
			}
		}
		return fmt.Sprintf("%s handled %v", name, given), nil
	}
}

// model answers with the first entry of `model` whose `match` (and `requires`, when it has one) is in the messages.
func (o *observedAgent) model(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
	raw, err := encodeJSON(request.Messages)
	if err != nil {
		return types.ModelResponse{}, err
	}
	o.mu.Lock()
	o.requests = append(o.requests, request)
	o.mu.Unlock()
	for _, item := range asSlice(o.spec["model"]) {
		entry := asMap(item)
		if !strings.Contains(raw, asString(entry["match"])) || !strings.Contains(raw, asString(entry["requires"])) {
			continue
		}
		answer := types.ModelResponse{}
		if content, ok := entry["content"].(string); ok {
			answer.Content = &content
		}
		calls := []types.ToolCall{}
		for _, call := range asSlice(entry["tool_calls"]) {
			member := asMap(call)
			calls = append(calls, types.ToolCall{ID: asString(member["id"]), Name: asString(member["name"]), Arguments: asMap(member["arguments"])})
		}
		answer.ToolCalls = &calls
		return answer, nil
	}
	return types.ModelResponse{}, fmt.Errorf("no model entry matches %s", raw)
}

func (o *observedAgent) decide(request any) (any, error) {
	asked := asMap(request)
	o.mu.Lock()
	defer o.mu.Unlock()
	o.policy = append(o.policy, map[string]any{"action": asked["action"], "target_tool": asked["target_tool"], "payload": asked["payload"]})
	return map[string]any{"allowed": !slices.Contains(asSlice(o.spec["policy_denies"]), asked["payload"]), "reason": "denied by the policy"}, nil
}

func (o *observedAgent) event(event types.StreamEvent) error {
	var members any
	if data, ok := event.Data.(map[string]any); ok {
		names := []string{}
		for name := range data {
			names = append(names, name)
		}
		sort.Strings(names)
		members = names
	}
	o.mu.Lock()
	o.events = append(o.events, map[string]any{"type": event.EventType, "members": members})
	o.mu.Unlock()
	if o.spec["on_event"] == "fail" {
		return errors.New("the event function failed")
	}
	return nil
}

func (o *observedAgent) tools(items []any) []ish.Tool {
	out := []ish.Tool{}
	for _, item := range items {
		entry := asMap(item)
		tool := ish.Tool{Name: asString(entry["name"]), Description: asString(entry["description"]), Parameters: "order: string",
			Function: o.function(asString(entry["name"]), asString(entry["behaviour"]))}
		if readOnly, ok := entry["read_only"].(bool); ok {
			tool.ReadOnly = &readOnly
		}
		tool.RequiresApproval = entry["requires_approval"] == true
		out = append(out, tool)
	}
	return out
}

// agent is the agent of the case, built from public values only.
func (o *observedAgent) agent(store *ish.Persistence, tools []any) ish.Agent {
	agent := ish.Agent{Name: new("clerk"), Instructions: new("Answer briefly."), Persistence: store,
		Tools: o.tools(tools), Workflows: o.tools(asSlice(o.spec["workflows"]))}
	for _, item := range asSlice(o.spec["subagents"]) {
		entry := asMap(item)
		agent.Subagents = append(agent.Subagents, ish.Subagent{Name: asString(entry["name"]), Description: asString(entry["description"]),
			Function: o.function(asString(entry["name"]), "")})
	}
	if o.spec["model"] != nil {
		agent.ModelHandler = o.model
	} else {
		agent.ModelConfig = map[string]any{"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.Getenv("ISH_CONFORMANCE_MOCK_URL"),
			"api_key": "conformance-test-key"}
	}
	if o.spec["policy_denies"] != nil {
		agent.PolicyHandler, agent.SanitizeLiteralArguments = o.decide, true
	}
	if o.spec["on_event"] != nil {
		agent.OnEvent = o.event
	}
	if o.spec["persistence_hooks"] == true {
		agent.PersistenceHooks = map[string]func(map[string]any, *ish.Cancellation) (any, error){
			"start_trace": func(map[string]any, *ish.Cancellation) (any, error) { return nil, nil },
		}
	}
	return agent
}

func (o *observedAgent) callsSoFar() []string {
	o.mu.Lock()
	defer o.mu.Unlock()
	return append([]string{}, o.calls...)
}

// report is what the functions saw: the calls in order, the policy requests, the tools offered with the first model request and the
// tool results the last one carried.
func (o *observedAgent) report() map[string]any {
	o.mu.Lock()
	defer o.mu.Unlock()
	offered, results, eventTypes := []string{}, []string{}, []any{}
	if len(o.requests) > 0 {
		for _, tool := range o.requests[0].Tools {
			offered = append(offered, asString(asMap(asMap(tool)["function"])["name"]))
		}
		sort.Strings(offered)
		for _, message := range o.requests[len(o.requests)-1].Messages {
			if message.Role != "tool" || message.Content == nil {
				continue
			}
			text := ""
			for _, part := range *message.Content {
				if textPart, ok := part.(types.TextPart); ok {
					text += textPart.Text
				}
			}
			results = append(results, text)
		}
	}
	for _, event := range o.events {
		eventTypes = append(eventTypes, asMap(event)["type"])
	}
	return map[string]any{"calls": append([]string{}, o.calls...), "policy": append([]any{}, o.policy...), "offered": offered,
		"tool_results": results, "event_types": eventTypes}
}

// sessionOutcome is the answer of a run or a turn, or the code of the error it ended with.
func sessionOutcome(answer types.AgentRunResponse, err error) map[string]any {
	if err != nil {
		return map[string]any{"code": errorCode(err)}
	}
	return map[string]any{"content": answer.Content, "stop_reason": string(answer.StopReason)}
}

// sessionTurns drives the turns of one session: the answers left for its permission requests and the requests it got.
type sessionTurns struct {
	observed    *observedAgent
	session     *ish.AgentSession
	answers     []any
	permissions []any
}

// turn is one turn read to its end; each permission request is recorded and gets the next answer. With cancel, the turn is cancelled
// while its function runs.
func (t *sessionTurns) turn(prompt string, cancel bool) (map[string]any, error) {
	stream, err := t.session.Prompt(prompt)
	if err != nil {
		return nil, err
	}
	for event, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
		switch {
		case event.EventType == "permission_requested":
			data := asMap(event.Data)
			options := []any{}
			for _, option := range asSlice(data["options"]) {
				options = append(options, asMap(option)["option_id"])
			}
			t.permissions = append(t.permissions, map[string]any{"tool": data["tool"], "arguments": data["arguments"],
				"calls_before": t.observed.callsSoFar(), "options": options})
			if len(t.answers) == 0 {
				return nil, errors.New("the case has no answer left for a permission request")
			}
			answer := types.PermissionOptionId(asString(t.answers[0]))
			t.answers = t.answers[1:]
			if err := t.session.AnswerPermission(asString(data["request_id"]), answer); err != nil {
				return nil, err
			}
		case cancel && event.EventType == "tool_start":
			if err := reached(t.observed.started, "the function's start"); err != nil {
				return nil, err
			}
			if err := t.session.Cancel(); err != nil {
				return nil, err
			}
		}
	}
	return sessionOutcome(stream.Result()), nil
}

// sessionOptions is the options of the case's session: the ones it gives, none by default.
func sessionOptions(spec map[string]any) types.AgentSessionOptions {
	options := types.AgentSessionOptions{}
	if mode := asString(spec["mode"]); mode != "" {
		options.Mode = new(types.SessionMode(mode))
	}
	if interactive, ok := spec["interactive"].(bool); ok {
		options.Interactive = &interactive
	}
	return options
}

// driveSession sends every prompt as a turn of one session.
func driveSession(spec map[string]any, store *ish.Persistence) (_ any, err error) {
	observed := newObservedAgent(spec)
	session, err := observed.agent(store, asSlice(spec["tools"])).StartSessionWith(sessionOptions(spec))
	if err != nil {
		return nil, err
	}
	turns := &sessionTurns{observed: observed, session: session, answers: asSlice(spec["answers"]), permissions: []any{}}
	answered, err := turns.all(asSlice(spec["prompts"]), false)
	if err = errors.Join(err, session.Close()); err != nil {
		return nil, err
	}
	out := observed.report()
	out["turns"], out["permissions"], out["function_cancelled"] = answered, turns.permissions, false
	if spec["as_in_run"] == true { // the same agent and prompts through Run: the same outcome, functions, policy requests and events
		run := newObservedAgent(spec)
		agent := run.agent(nil, asSlice(spec["tools"]))
		runs := []any{}
		for _, prompt := range asSlice(spec["prompts"]) {
			runs = append(runs, sessionOutcome(agent.Run(asString(prompt))))
		}
		out["as_in_run"] = map[string]any{"turns": reflect.DeepEqual(runs, answered), "calls": reflect.DeepEqual(run.calls, observed.calls),
			"policy": reflect.DeepEqual(run.policy, observed.policy), "events": reflect.DeepEqual(run.events, observed.events)}
	}
	return out, nil
}

// all sends the prompts one after the other; with cancelFirst the first turn is cancelled while its function runs.
func (t *sessionTurns) all(prompts []any, cancelFirst bool) ([]any, error) {
	turns := []any{}
	for index, prompt := range prompts {
		answered, err := t.turn(asString(prompt), cancelFirst && index == 0)
		if err != nil {
			return nil, err
		}
		turns = append(turns, answered)
	}
	return turns, nil
}

// driveCancel cancels the first turn while its function runs; the session then answers the other prompts.
func driveCancel(spec map[string]any, store *ish.Persistence) (any, error) {
	observed := newObservedAgent(spec)
	session, err := observed.agent(store, asSlice(spec["tools"])).StartSession()
	if err != nil {
		return nil, err
	}
	turns := &sessionTurns{observed: observed, session: session, permissions: []any{}}
	answered, err := turns.all(asSlice(spec["prompts"]), true)
	cancelled := err == nil && len(observed.callsSoFar()) > 0 && reached(observed.cancelled, "the function's cancellation") == nil
	if err = errors.Join(err, session.Close()); err != nil {
		return nil, err
	}
	out := observed.report()
	out["turns"], out["permissions"], out["function_cancelled"] = answered, turns.permissions, cancelled
	// Whether the abandoned call's late result or Rust's note about it is in the history is a race the case does not decide.
	delete(out, "tool_results")
	return out, nil
}

// driveTwoSessions runs one agent, one session per prompt, both turns at once.
func driveTwoSessions(spec map[string]any, store *ish.Persistence) (any, error) {
	observed := newObservedAgent(spec)
	agent := observed.agent(store, asSlice(spec["tools"]))
	prompts := asSlice(spec["prompts"])
	sessions := make([]*ish.AgentSession, len(prompts))
	for index := range prompts {
		session, err := agent.StartSession()
		if err != nil {
			return nil, err
		}
		sessions[index] = session
	}
	turns, failures := make([]any, len(prompts)), make([]error, len(prompts))
	var running sync.WaitGroup
	for index, prompt := range prompts {
		running.Go(func() {
			turns[index], failures[index] = (&sessionTurns{observed: observed, session: sessions[index]}).turn(asString(prompt), false)
		})
	}
	running.Wait()
	for _, session := range sessions {
		failures = append(failures, session.Close())
	}
	calls := observed.callsSoFar()
	sort.Strings(calls)
	return map[string]any{"turns": turns, "calls": calls}, errors.Join(failures...)
}

// driveLoad starts a session by the first of `agents` (each a list of tools) and loads it by every later one from the store reopened on the
// same file; one prompt per agent.
func driveLoad(spec map[string]any, store *ish.Persistence, path string) (any, error) {
	turns, permissions, answers := []any{}, []any{}, asSlice(spec["answers"])
	calls, offered, results, first, same := []any{}, []any{}, any(nil), "", true
	for index, tools := range asSlice(spec["agents"]) {
		observed := newObservedAgent(spec)
		var session *ish.AgentSession
		var err error
		if index == 0 {
			session, err = observed.agent(store, asSlice(tools)).StartSessionWith(sessionOptions(spec))
		} else {
			if store, err = ish.NewPersistence(ish.PersistenceOptions{Path: path}); err != nil {
				return nil, err
			}
			session, err = observed.agent(store, asSlice(tools)).LoadSession(first)
		}
		if err != nil {
			return nil, errors.Join(err, store.Close())
		}
		id, idErr := session.ID()
		if index == 0 {
			first = id
		}
		same = same && id == first
		driven := &sessionTurns{observed: observed, session: session, answers: answers, permissions: permissions}
		answered, err := driven.turn(asString(asSlice(spec["prompts"])[index]), false)
		if err = errors.Join(idErr, err, session.Close(), store.Close()); err != nil {
			return nil, err
		}
		answers, permissions = driven.answers, driven.permissions
		report := observed.report()
		turns, calls, offered, results = append(turns, answered), append(calls, report["calls"]), append(offered, report["offered"]), report["tool_results"]
	}
	return map[string]any{"turns": turns, "permissions": permissions, "same_session": same, "calls": calls, "offered": offered, "tool_results": results}, nil
}

// driveHTTP drives the session API of ServeHttp with a plain HTTP client.
func driveHTTP(spec map[string]any, store *ish.Persistence) (_ any, err error) {
	observed := newObservedAgent(spec)
	server, err := observed.agent(store, asSlice(spec["tools"])).ServeHttpWith(types.SessionHttpServerOptions{Port: new(0), AuthToken: "conformance"})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, server.Close()) }()
	address, err := server.Address()
	if err != nil {
		return nil, err
	}
	client := &http.Client{Timeout: sessionWait, Transport: &http.Transport{}}
	status := []int{}
	post := func(path string, body map[string]any) ([]byte, error) {
		encoded, err := encodeJSON(body)
		if err != nil {
			return nil, err
		}
		request, err := http.NewRequest(http.MethodPost, fmt.Sprintf("http://%s:%d%s", address.Host, address.Port, path), strings.NewReader(encoded))
		if err != nil {
			return nil, err
		}
		request.Header.Set("Content-Type", "application/json")
		request.Header.Set("Authorization", "Bearer conformance")
		response, err := client.Do(request)
		if err != nil {
			return nil, err
		}
		defer response.Body.Close()
		status = append(status, response.StatusCode)
		return io.ReadAll(response.Body)
	}
	created, err := post("/api/sessions", map[string]any{})
	if err != nil {
		return nil, err
	}
	var session map[string]any
	if err := json.Unmarshal(created, &session); err != nil {
		return nil, err
	}
	reply, err := post("/api/sessions/"+asString(session["session_id"])+"/prompt", map[string]any{"text": asSlice(spec["prompts"])[0]})
	if err != nil {
		return nil, err
	}
	toolResults, text, stopReason := []any{}, "", []any{}
	for _, line := range bytes.Split(reply, []byte("\n")) {
		data, found := bytes.CutPrefix(line, []byte("data: "))
		if !found {
			continue
		}
		var event map[string]any
		if err := json.Unmarshal(data, &event); err != nil {
			return nil, err
		}
		payload := asMap(event["payload"])
		switch event["kind"] {
		case "tool_end":
			toolResults = append(toolResults, map[string]any{"name": payload["name"], "status": payload["status"], "result": payload["result"]})
		case "token":
			text += asString(payload["text"])
		case "turn_end":
			stopReason = append(stopReason, payload["stop_reason"])
		}
	}
	return map[string]any{"status": status, "calls": observed.callsSoFar(), "tool_results": toolResults, "text": text, "stop_reason": stopReason}, nil
}

// serveSessionACP is the child process of driveACP: the agent of the case, served on standard input and output until the client closes
// them.
func serveSessionACP() error {
	var testCase map[string]any
	if err := json.Unmarshal([]byte(os.Getenv("ISH_CONFORMANCE_CASE_JSON")), &testCase); err != nil {
		return err
	}
	spec := asMap(testCase["session"])
	return newObservedAgent(spec).agent(nil, asSlice(spec["tools"])).ServeAcp()
}

// driveACP is a client of the Agent Client Protocol over a child process's standard input and output, one JSON-RPC message per line.
func driveACP(spec map[string]any, folder string) (any, error) {
	program, err := os.Executable()
	if err != nil {
		return nil, err
	}
	child := exec.Command(program)
	child.Env = append(os.Environ(), sessionACPChild+"=1")
	child.Stderr = os.Stderr
	input, err := child.StdinPipe()
	if err != nil {
		return nil, err
	}
	output, err := child.StdoutPipe()
	if err != nil {
		return nil, err
	}
	if err := child.Start(); err != nil {
		return nil, err
	}
	watchdog := time.AfterFunc(2*sessionWait, func() { _ = child.Process.Kill() }) // a child that never answers ends the reads below
	defer watchdog.Stop()
	reader := bufio.NewReader(output)
	updates, nextID := []map[string]any{}, 0
	request := func(method string, params map[string]any) (map[string]any, error) {
		nextID++
		message, err := encodeJSON(map[string]any{"jsonrpc": "2.0", "id": nextID, "method": method, "params": params})
		if err != nil {
			return nil, err
		}
		if _, err := io.WriteString(input, message+"\n"); err != nil {
			return nil, err
		}
		for {
			line, err := reader.ReadBytes('\n')
			if err != nil {
				return nil, fmt.Errorf("the ACP server ended before it answered %s: %w", method, err)
			}
			var answer map[string]any
			if err := json.Unmarshal(line, &answer); err != nil {
				return nil, err
			}
			if answer["method"] == "session/update" {
				updates = append(updates, asMap(asMap(answer["params"])["update"]))
			} else if answer["id"] == float64(nextID) && answer["method"] == nil {
				return answer, nil
			}
		}
	}
	initialized, err := request("initialize", map[string]any{"protocolVersion": 1, "clientCapabilities": map[string]any{}})
	if err != nil {
		return nil, err
	}
	created, err := request("session/new", map[string]any{"cwd": folder, "mcpServers": []any{}})
	if err != nil {
		return nil, err
	}
	answered, err := request("session/prompt", map[string]any{"sessionId": asMap(created["result"])["sessionId"],
		"prompt": []any{map[string]any{"type": "text", "text": asSlice(spec["prompts"])[0]}}})
	if err != nil {
		return nil, err
	}
	if err := input.Close(); err != nil {
		return nil, err
	}
	var exit *exec.ExitError
	if err := child.Wait(); err != nil && !errors.As(err, &exit) {
		return nil, err
	}
	toolResults, text := []any{}, ""
	for _, update := range updates {
		switch update["sessionUpdate"] {
		case "tool_call_update":
			toolResults = append(toolResults, map[string]any{"status": update["status"], "result": update["rawOutput"]})
		case "agent_message_chunk":
			text += asString(asMap(update["content"])["text"])
		}
	}
	return map[string]any{"protocol_version": asMap(initialized["result"])["protocolVersion"], "tool_results": toolResults, "text": text,
		"stop_reason": asMap(answered["result"])["stopReason"], "error": asMap(answered["error"])["message"], "exit_code": child.ProcessState.ExitCode()}, nil
}

// sessionFunctionsResults is the observation of a session_functions case; an agent the SDK or Rust refuses gives the refusal's code and
// whether it names the member.
func sessionFunctionsResults(testCase map[string]any) (out any, err error) {
	spec, folder := asMap(testCase["session"]), asString(testCase["storage_path"])
	if err := os.MkdirAll(folder, 0o755); err != nil {
		return nil, err
	}
	if spec["drive"] == "acp" {
		return driveACP(spec, folder)
	}
	path := filepath.Join(folder, "sessions.db")
	store, err := ish.NewPersistence(ish.PersistenceOptions{Path: path})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, store.Close()) }()
	switch spec["drive"] {
	case "two_sessions":
		out, err = driveTwoSessions(spec, store)
	case "load":
		out, err = driveLoad(spec, store, path)
	case "http":
		out, err = driveHTTP(spec, store)
	case "cancel":
		out, err = driveCancel(spec, store)
	default:
		out, err = driveSession(spec, store)
	}
	if code := errorCode(err); err != nil && code != nil {
		names := strings.Contains(err.Error(), "persistence_hooks") || strings.Contains(err.Error(), "host_persistence")
		return map[string]any{"refused": code, "names_the_member": names}, nil
	}
	return out, err
}
