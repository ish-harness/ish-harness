package main

// session_functions.go: the case kind `session_functions`, an agent's own functions in its sessions, through the public surface of the
// SDK (Agent.StartSession, LoadSession; ServeHttp and ServeAcp with them are the case kind `session_entries`). The member
// `session` of a case says what the agent has, what its model answers and how the session is driven; every runner reports the same observation.

import (
	"errors"
	"fmt"
	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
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
	// session is the session the function of `call_session` calls.
	session      *ish.AgentSession
	sessionCalls []any
	// token is what stands for the case's `secret` wherever the model can see it.
	token string
}

func newObservedAgent(spec map[string]any) *observedAgent {
	return &observedAgent{spec: spec, calls: []string{}, events: []any{}, policy: []any{}, sessionCalls: []any{},
		started: make(chan struct{}), cancelled: make(chan struct{}), meeting: make(chan struct{})}
}

// function is the function of a tool or subagent of the case; its `behaviour` says what it does besides answering.
func (o *observedAgent) function(item map[string]any) func(map[string]any, *ish.Cancellation) (any, error) {
	name, behaviour := asString(item["name"]), asString(item["behaviour"])
	if !slices.Contains([]string{"", "answer", "meet", "wait_for_cancel", "throw", "call_session", "hold"}, behaviour) {
		panic(fmt.Sprintf("unknown behaviour '%s' of '%s'", behaviour, name))
	}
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
		noted := o.note(name, given)
		o.mu.Unlock()
		if noted != nil {
			return nil, noted
		}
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
		case "hold": // outlasts the cancellation of its call, until run.py lets it go
			fired, err := cancellation.Wait(new(sessionWait.Seconds()))
			if err != nil {
				return nil, err
			}
			if !fired {
				return nil, errors.New("the call was never cancelled")
			}
			for deadline := time.Now().Add(sessionWait); ; time.Sleep(10 * time.Millisecond) {
				if _, err := os.Stat(asString(o.spec["calls_file"]) + ".release"); err == nil {
					break
				}
				if time.Now().After(deadline) {
					return nil, errors.New("the call was never released")
				}
			}
		case "throw":
			return nil, fmt.Errorf("%s failed on %v", name, given)
		case "call_session":
			for _, call := range asSlice(item["session_calls"]) {
				answer, err := callSession(o.session, asMap(call))
				if err != nil {
					return nil, err
				}
				o.mu.Lock()
				o.sessionCalls = append(o.sessionCalls, answer)
				o.mu.Unlock()
			}
		}
		if result, ok := item["result"].(string); ok {
			return result, nil
		}
		return fmt.Sprintf("%s handled %v", name, given), nil
	}
}

// note writes a call of a session_entries case where run.py reads it.
func (o *observedAgent) note(name string, given any) error {
	path, ok := o.spec["calls_file"].(string)
	if !ok {
		return nil
	}
	file, err := os.OpenFile(path, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	if err != nil {
		return err
	}
	_, err = fmt.Fprintf(file, "%s %v\n", name, given)
	return errors.Join(err, file.Close())
}

// callSession is what the session answers one call of a function that runs in its turn: a value, or the code of the error.
func callSession(session *ish.AgentSession, call map[string]any) (any, error) {
	var err error
	switch call["call"] {
	case "config":
		var options []types.ConfigOption
		if options, err = session.Config(); err == nil {
			config := []any{}
			for _, option := range options {
				config = append(config, map[string]any{"key": option.Key, "value": option.Value})
			}
			return map[string]any{"config": config}, nil
		}
	case "set_mode":
		var mode types.SessionMode
		if mode, err = session.SetMode(types.SessionMode(asString(call["mode"]))); err == nil {
			return map[string]any{"mode": string(mode)}, nil
		}
	case "prompt":
		if _, err = session.Prompt(asString(call["text"])); err == nil {
			return map[string]any{"prompt": "started"}, nil
		}
	default:
		return nil, fmt.Errorf("unknown session call '%v'", call["call"])
	}
	if code := errorCode(err); code != nil {
		return map[string]any{"code": code}, nil
	}
	return nil, err
}

// model answers with the first entry of `model` whose `match` (and `requires`, when it has one) is in the messages; an argument `$secret` is
// the token of the case's secret.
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
		if failure, ok := entry["throw"].(string); ok {
			return types.ModelResponse{}, errors.New(failure)
		}
		answer := types.ModelResponse{}
		if content, ok := entry["content"].(string); ok {
			answer.Content = &content
		}
		calls := []types.ToolCall{}
		for _, call := range asSlice(entry["tool_calls"]) {
			member, arguments := asMap(call), map[string]any{}
			for name, value := range asMap(member["arguments"]) {
				if value == "$secret" {
					value = o.token
				}
				arguments[name] = value
			}
			calls = append(calls, types.ToolCall{ID: asString(member["id"]), Name: asString(member["name"]), Arguments: arguments})
		}
		answer.ToolCalls = &calls
		answer.PromptTokens = wholeNumber(entry["prompt_tokens"])
		return answer, nil
	}
	return types.ModelResponse{}, fmt.Errorf("no model entry matches %s", raw)
}

func (o *observedAgent) decide(request any) (any, error) {
	asked := asMap(request)
	o.mu.Lock()
	defer o.mu.Unlock()
	o.policy = append(o.policy, map[string]any{"action": asked["action"], "target_tool": asked["target_tool"], "payload": asked["payload"]})
	if failure, ok := o.spec["policy_throws"].(string); ok {
		return nil, errors.New(failure)
	}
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

// wholeNumber is the number a case gives, nil when it gives none.
func wholeNumber(value any) *int {
	if number, ok := asInt64(value); ok {
		return new(int(number))
	}
	return nil
}

func (o *observedAgent) tools(items []any) []ish.Tool {
	out := []ish.Tool{}
	for _, item := range items {
		entry := asMap(item)
		tool := ish.Tool{Name: asString(entry["name"]), Description: asString(entry["description"]), Parameters: "order: string",
			Function: o.function(entry)}
		if readOnly, ok := entry["read_only"].(bool); ok {
			tool.ReadOnly = &readOnly
		}
		tool.RequiresApproval = entry["requires_approval"] == true
		if mutates, ok := entry["mutates"].(bool); ok {
			tool.Mutates = &mutates
		}
		for _, path := range asSlice(entry["secret_inputs"]) {
			tool.SecretInputs = append(tool.SecretInputs, asString(path))
		}
		tool.MaxResultChars = wholeNumber(entry["max_result_chars"])
		out = append(out, tool)
	}
	return out
}

// agent is the agent of the case, built from public values only.
func (o *observedAgent) agent(store *ish.Persistence, tools []any) ish.Agent {
	agent := ish.Agent{Name: new("clerk"), Instructions: new("Answer briefly."), Persistence: store,
		Tools: o.tools(tools), Workflows: o.tools(asSlice(o.spec["workflows"])),
		Subagents: []ish.Subagent{}} // as the other five runners give it: a list, empty without subagents
	for _, item := range asSlice(o.spec["subagents"]) {
		entry := asMap(item)
		agent.Subagents = append(agent.Subagents, ish.Subagent{Name: asString(entry["name"]), Description: asString(entry["description"]),
			Function: o.function(entry)})
	}
	if o.spec["model"] != nil {
		agent.ModelHandler = o.model
	} else {
		agent.ModelConfig = map[string]any{"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.Getenv("ISH_CONFORMANCE_MOCK_URL"),
			"api_key": "conformance-test-key"}
	}
	if o.spec["policy_denies"] != nil || o.spec["policy_throws"] != nil {
		agent.PolicyHandler, agent.SanitizeLiteralArguments = o.decide, true
	}
	if o.spec["on_event"] != nil {
		agent.OnEvent = o.event
	}
	agent.MaxToolResultChars = wholeNumber(o.spec["max_tool_result_chars"])
	if tools, given := o.spec["operation_tools"].([]any); given {
		agent.ContextTools = tools // tools Rust runs itself, as descriptors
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

// resultsRead is the tool results of its own turn (after the last user message) each model request carried.
func (o *observedAgent) resultsRead() [][]string {
	read := [][]string{}
	for _, request := range o.requests {
		results := []string{}
		for _, message := range request.Messages {
			switch message.Role {
			case "user":
				results = []string{}
			case "tool":
				results = append(results, messageText(message))
			}
		}
		read = append(read, results)
	}
	return read
}

// report is what the functions saw: the calls in order, the policy requests, the tools offered with the first model request, the tool
// results the last one carried, and what the session answered a function that called it.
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
			if message.Role == "tool" {
				results = append(results, messageText(message))
			}
		}
	}
	for _, event := range o.events {
		eventTypes = append(eventTypes, asMap(event)["type"])
	}
	return map[string]any{"calls": append([]string{}, o.calls...), "policy": append([]any{}, o.policy...), "offered": offered,
		"tool_results": results, "event_types": eventTypes, "session_calls": o.sessionCalls}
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

// turn is one turn read to its end; each permission request is recorded and gets the next answer. A given stop is
// called while its function runs.
func (t *sessionTurns) turn(prompt string, stop func() error) (map[string]any, error) {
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
		case stop != nil && event.EventType == "tool_start":
			if err := reached(t.observed.started, "the function's start"); err != nil {
				return nil, err
			}
			if err := stop(); err != nil {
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
		options.Interactive = interactive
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
	observed.session = session
	if spec["drop_agent"] == true { // the session alone keeps the agent's functions
		runtime.GC()
	}
	turns := &sessionTurns{observed: observed, session: session, answers: asSlice(spec["answers"]), permissions: []any{}}
	answered, err := turns.all(asSlice(spec["prompts"]))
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
			"policy": reflect.DeepEqual(run.policy, observed.policy), "events": reflect.DeepEqual(run.events, observed.events),
			"tool_results": reflect.DeepEqual(run.resultsRead(), observed.resultsRead())}
	}
	return out, nil
}

// all sends the prompts one after the other.
func (t *sessionTurns) all(prompts []any) ([]any, error) {
	turns := []any{}
	for _, prompt := range prompts {
		answered, err := t.turn(asString(prompt), nil)
		if err != nil {
			return nil, err
		}
		turns = append(turns, answered)
	}
	return turns, nil
}

// driveStopped stops the first turn while its function runs, by a cancel or a close of the session (the drive's name); then the other
// prompts.
func driveStopped(spec map[string]any, store *ish.Persistence) (any, error) {
	observed := newObservedAgent(spec)
	session, err := observed.agent(store, asSlice(spec["tools"])).StartSession()
	if err != nil {
		return nil, err
	}
	stop, closes := session.Cancel, spec["drive"] == "close"
	if closes {
		stop = session.Close
	}
	turns := &sessionTurns{observed: observed, session: session, permissions: []any{}}
	answered := []any{}
	for _, prompt := range asSlice(spec["prompts"]) {
		turn, err := turns.turn(asString(prompt), stop)
		if code := errorCode(err); code != nil {
			turn = map[string]any{"code": code}
		} else if err != nil {
			return nil, errors.Join(err, session.Close())
		}
		answered, stop = append(answered, turn), nil
	}
	cancelled := len(observed.callsSoFar()) > 0 && reached(observed.cancelled, "the function's cancellation") == nil
	if !closes {
		if err := session.Close(); err != nil {
			return nil, err
		}
	}
	out := observed.report()
	out["turns"], out["permissions"], out["function_cancelled"] = answered, turns.permissions, cancelled
	return out, nil
}

// driveSecret is one turn whose model gives the function the token of the case's `secret`: the calls the function got, and the places that
// show the secret or its token: the events of the turn, its permission requests, the log of the session, the file of the store and the
// model's history.
func driveSecret(spec map[string]any, folder string) (any, error) {
	observed, answers, places := newObservedAgent(spec), asSlice(spec["answers"]), map[string]string{}
	path := filepath.Join(folder, "sessions.db")
	store, err := ish.NewPersistence(ish.PersistenceOptions{Path: path})
	if err != nil {
		return nil, err
	}
	masker, err := ish.NewSecretMasker(ish.SecretMaskerOptions{})
	if err != nil {
		return nil, errors.Join(err, store.Close())
	}
	observed.token, err = masker.Register(asString(spec["secret"]))
	if err != nil {
		return nil, errors.Join(err, masker.Close(), store.Close())
	}
	agent := observed.agent(store, asSlice(spec["tools"]))
	agent.SecretMasker = masker
	session, err := agent.StartSessionWith(sessionOptions(spec))
	if err != nil {
		return nil, errors.Join(err, masker.Close(), store.Close())
	}
	answered, err := secretTurn(session, asString(asSlice(spec["prompts"])[0]), answers, places)
	if err = errors.Join(err, session.Close(), masker.Close(), store.Close()); err != nil {
		return nil, err
	}
	// the store's files: a committed row is in the write-ahead log until a checkpoint moves it, so the log is read first
	logged, err := os.ReadFile(path + "-wal")
	if err != nil && !os.IsNotExist(err) {
		return nil, err
	}
	kept, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	places["file"] = string(logged) + string(kept)
	for _, request := range observed.requests {
		history, err := encodeJSON(request.Messages)
		if err != nil {
			return nil, err
		}
		places["history"] += history
	}
	shown := func(text string) []string {
		in := []string{}
		for place, content := range places {
			if strings.Contains(content, text) {
				in = append(in, place)
			}
		}
		sort.Strings(in)
		return in
	}
	return map[string]any{"turn": answered, "calls": observed.callsSoFar(), "secret_in": shown(asString(spec["secret"])), "token_in": shown(observed.token)}, nil
}

// secretTurn is the turn of driveSecret; it adds the text of the turn's events, of its permission requests and of the session's log to places.
func secretTurn(session *ish.AgentSession, prompt string, answers []any, places map[string]string) (map[string]any, error) {
	stream, err := session.Prompt(prompt)
	if err != nil {
		return nil, err
	}
	for event, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
		data, err := encodeJSON(event.Data)
		if err != nil {
			return nil, err
		}
		if event.EventType != "permission_requested" {
			places["events"] += data
			continue
		}
		places["questions"] += data
		if len(answers) == 0 {
			return nil, errors.New("the case has no answer left for a permission request")
		}
		answer := types.PermissionOptionId(asString(answers[0]))
		answers = answers[1:]
		if err := session.AnswerPermission(asString(asMap(event.Data)["request_id"]), answer); err != nil {
			return nil, err
		}
	}
	stored, err := session.Events()
	if err != nil {
		return nil, err
	}
	for entry, err := range stored.Events() {
		if err != nil {
			return nil, err
		}
		payload, err := encodeJSON(entry.Payload)
		if err != nil {
			return nil, err
		}
		places["log"] += payload
		if entry.Kind == "turn_end" {
			break
		}
	}
	return sessionOutcome(stream.Result()), stored.Close()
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
			turns[index], failures[index] = (&sessionTurns{observed: observed, session: sessions[index]}).turn(asString(prompt), nil)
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

// driveLoad starts a session by the first of `agents` (each a list of tools) and loads it by every later one, each with a store
// of its own on the same file; one prompt per agent.
func driveLoad(spec map[string]any, path string) (any, error) {
	turns, permissions, answers := []any{}, []any{}, asSlice(spec["answers"])
	calls, offered, results, first, same := []any{}, []any{}, any(nil), "", true
	for index, tools := range asSlice(spec["agents"]) {
		observed := newObservedAgent(spec)
		store, err := ish.NewPersistence(ish.PersistenceOptions{Path: path})
		if err != nil {
			return nil, err
		}
		var session *ish.AgentSession
		if index == 0 {
			session, err = observed.agent(store, asSlice(tools)).StartSessionWith(sessionOptions(spec))
		} else {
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
		answered, err := driven.turn(asString(asSlice(spec["prompts"])[index]), nil)
		if err = errors.Join(idErr, err, session.Close(), store.Close()); err != nil {
			return nil, err
		}
		answers, permissions = driven.answers, driven.permissions
		report := observed.report()
		turns, calls, offered, results = append(turns, answered), append(calls, report["calls"]), append(offered, report["offered"]), report["tool_results"]
	}
	return map[string]any{"turns": turns, "permissions": permissions, "same_session": same, "calls": calls, "offered": offered, "tool_results": results}, nil
}

// writeFiles makes the folder of the case's sandbox, with its `files`.
func writeFiles(spec map[string]any, folder string) (string, error) {
	root := filepath.Join(folder, "work")
	for name, text := range asMap(spec["files"]) {
		path := filepath.Join(root, name)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			return "", err
		}
		if err := os.WriteFile(path, []byte(asString(text)), 0o644); err != nil {
			return "", err
		}
	}
	return root, nil
}

// readFiles is the text of each of the case's `files` now, nil for one that is gone.
func readFiles(spec map[string]any, root string) (map[string]any, error) {
	files := map[string]any{}
	for name := range asMap(spec["files"]) {
		text, err := os.ReadFile(filepath.Join(root, name))
		switch {
		case err == nil:
			files[name] = string(text)
		case errors.Is(err, os.ErrNotExist):
			files[name] = nil
		default:
			return nil, err
		}
	}
	return files, nil
}

// driveMovedFolder starts a session in the folder `cwd`, which is then removed; each of `loads` loads it, with a `cwd` or none, and prompts
// it or is refused.
func driveMovedFolder(spec map[string]any, folder string) (_ any, err error) {
	observed, loads := newObservedAgent(spec), []any{}
	root, err := writeFiles(spec, folder)
	if err != nil {
		return nil, err
	}
	store, err := ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(folder, "sessions.db")})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, store.Close()) }()
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: &root})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, sandbox.Close()) }()
	agent := observed.agent(store, asSlice(spec["tools"]))
	agent.Sandbox = sandbox
	first, err := agent.StartSessionWith(types.AgentSessionOptions{Cwd: new(asString(spec["cwd"]))})
	if err != nil {
		return nil, err
	}
	started, err := first.ID()
	moved := filepath.Join(root, asString(spec["cwd"]))
	if err = errors.Join(err, first.Close(), os.RemoveAll(moved)); err != nil {
		return nil, err
	}
	for _, item := range asSlice(spec["loads"]) {
		load := asMap(item)
		var session *ish.AgentSession
		if cwd, given := load["cwd"].(string); given {
			session, err = agent.LoadSessionWith(started, types.SessionLoadRequest{Cwd: new(cwd)})
		} else {
			session, err = agent.LoadSession(started)
		}
		if code := errorCode(err); code != nil {
			refusal, missing := refusalOf(load)
			if missing != nil {
				return nil, missing
			}
			saysWhy := strings.HasPrefix(err.Error(), refusal) && strings.HasSuffix(err.Error(), asString(load["advice"]))
			loads = append(loads, map[string]any{"refused": code, "message_as_expected": saysWhy})
			continue
		} else if err != nil {
			return nil, err
		}
		id, idErr := session.ID()
		turns := &sessionTurns{observed: observed, session: session}
		answered, turnErr := turns.turn(asString(load["prompt"]), nil)
		files, filesErr := readFiles(spec, root)
		if err = errors.Join(idErr, turnErr, filesErr, session.Close()); err != nil {
			return nil, err
		}
		loads = append(loads, map[string]any{"same_session": id == started, "turn": answered, "files": files})
	}
	_, gone := os.Stat(moved)
	return map[string]any{"loads": loads, "folder_came_back": !errors.Is(gone, os.ErrNotExist), "model_requests": len(observed.requests)}, nil
}

// driveFolders is an agent with a sandbox that holds `files`; for each of `cwds` a session with that folder and the prompt, or the refusal
// of its start.
func driveFolders(spec map[string]any, folder string) (_ any, err error) {
	observed, sessions := newObservedAgent(spec), []any{}
	root, err := writeFiles(spec, folder)
	if err != nil {
		return nil, err
	}
	store, err := ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(folder, "sessions.db")})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, store.Close()) }()
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: &root})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, sandbox.Close()) }()
	agent := observed.agent(store, asSlice(spec["tools"]))
	agent.Sandbox = sandbox
	for _, item := range asSlice(spec["cwds"]) {
		start := asMap(item)
		cwd := asString(start["cwd"])
		session, err := agent.StartSessionWith(types.AgentSessionOptions{Cwd: new(cwd)})
		if code := errorCode(err); code != nil {
			refusal, missing := refusalOf(start)
			if missing != nil {
				return nil, missing
			}
			sessions = append(sessions, map[string]any{"refused": code, "message_as_expected": strings.HasPrefix(err.Error(), refusal)})
			continue
		} else if err != nil {
			return nil, err
		}
		turns := &sessionTurns{observed: observed, session: session}
		answered, err := turns.turn(asString(asSlice(spec["prompts"])[0]), nil)
		if err = errors.Join(err, session.Close()); err != nil {
			return nil, err
		}
		sessions = append(sessions, answered)
	}
	files, err := readFiles(spec, root)
	if err != nil {
		return nil, err
	}
	return map[string]any{"sessions": sessions, "files": files, "model_requests": len(observed.requests), "tool_results": observed.report()["tool_results"]}, nil
}

// sessionDrives is how a case that needs one open store is driven.
// driveFleetJob: a turn launches a job of a fleet (the launch tool of `async_fleet.tool_definitions`), the session is closed, and only
// then the job's function runs the same agent with the job's `delegation`: that run's call is the job's, and `job` is what the fleet
// says of it.
func driveFleetJob(spec map[string]any, store *ish.Persistence) (_ any, err error) {
	observed := newObservedAgent(spec)
	turned, ran, closed := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var once, turnedOnce sync.Once
	release := func() { once.Do(func() { close(closed) }) }
	answeredTurns := func() { turnedOnce.Do(func() { close(turned) }) }
	fleet, err := ish.NewFleet([]ish.Subagent{{Name: "worker", Description: "Works", Function: func(args map[string]any, _ *ish.Cancellation) (any, error) {
		run := func(prompt string) (any, error) {
			agent := observed.agent(nil, asSlice(spec["tools"]))
			agent.Name, agent.Delegation = new("worker"), args["delegation"]
			answer, err := agent.Run(prompt)
			if err != nil {
				return nil, err
			}
			return answer.Content, nil
		}
		if err := reached(turned, "the turn never ended"); err != nil {
			return nil, err
		}
		if _, err := run("Get ready."); err != nil {
			return nil, err
		}
		close(ran)
		if err := reached(closed, "the session was never closed"); err != nil {
			return nil, err
		}
		return run(asString(args["prompt"]))
	}}}, ish.FleetOptions{})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, fleet.Close()) }()
	defer release()
	defer answeredTurns()
	handle, err := core.HandleOf(fleet)
	if err != nil {
		return nil, err
	}
	defs, err := (&IshClient{}).Invoke("async_fleet.tool_definitions", map[string]any{"handle": handle})
	if err != nil {
		return nil, err
	}
	launch := []any{}
	for _, tool := range asSlice(asMap(defs)["tools"]) {
		if asString(asMap(tool)["name"]) == "launch_subagent" {
			launch = append(launch, tool)
		}
	}
	spec["operation_tools"] = launch
	session, err := observed.agent(store, asSlice(spec["tools"])).StartSession()
	if err != nil {
		return nil, err
	}
	turns := &sessionTurns{observed: observed, session: session, permissions: []any{}}
	answered, err := turns.all(asSlice(spec["prompts"]))
	answeredTurns()
	if err == nil {
		err = reached(ran, "the job never ran")
	}
	if err = errors.Join(err, session.Close()); err != nil {
		return nil, err
	}
	release()
	if _, err := fleet.DrainWith(types.AsyncFleetDrainRequest{TimeoutSeconds: new(30.0)}); err != nil {
		return nil, err
	}
	jobs, err := fleet.List()
	if err != nil || len(jobs) == 0 {
		return nil, errors.Join(err, errors.New("no job"))
	}
	job := plain(jobs[0])
	out := observed.report()
	out["turns"], out["permissions"], out["function_cancelled"] = answered, turns.permissions, false
	out["model_requests"] = len(observed.requests)
	out["job"] = map[string]any{"status": asMap(job)["status"],
		"names_the_close": strings.Contains(asString(asMap(job)["error"]), "the session that started this work is closed"),
		"prompt_tokens":   asMap(asMap(asMap(job)["usage"])["total"])["prompt_tokens"]}
	return out, nil
}

var sessionDrives = map[string]func(map[string]any, *ish.Persistence) (any, error){
	"fleet_job": driveFleetJob,
	"session":   driveSession, "cancel": driveStopped, "close": driveStopped, "two_sessions": driveTwoSessions,
}

func driveSessions(spec map[string]any, folder string) (out any, err error) {
	path, name := filepath.Join(folder, "sessions.db"), asString(spec["drive"])
	switch name {
	case "load":
		return driveLoad(spec, path)
	case "folders":
		return driveFolders(spec, folder)
	case "secret":
		return driveSecret(spec, folder)
	case "moved_folder":
		return driveMovedFolder(spec, folder)
	}
	drive, known := sessionDrives[name]
	if !known {
		return nil, fmt.Errorf("unknown drive '%s'", name)
	}
	store, err := ish.NewPersistence(ish.PersistenceOptions{Path: path})
	if err != nil {
		return nil, err
	}
	defer func() { err = errors.Join(err, store.Close()) }()
	return drive(spec, store)
}

// sessionFunctionsResults is the observation of a session_functions case; an agent the SDK or Rust refuses gives the refusal's code and
// whether its message begins with the name of the case's `refused_member`.
func sessionFunctionsResults(testCase map[string]any) (any, error) {
	spec, folder := asMap(testCase["session"]), asString(testCase["storage_path"])
	if err := os.MkdirAll(folder, 0o755); err != nil {
		return nil, err
	}
	out, err := driveSessions(spec, folder)
	if code := errorCode(err); code != nil {
		member, named := spec["refused_member"].(string)
		return map[string]any{"refused": code, "names_the_member": named && strings.HasPrefix(err.Error(), member+": ")}, nil
	}
	return out, err
}

// refusalOf is the beginning the message of a refusal has to have; a case that states none for a refusal is an error, not a match.
func refusalOf(stated map[string]any) (string, error) {
	refusal, ok := stated["refusal"].(string)
	if !ok {
		return "", errors.New("the case states no refusal for a refused session")
	}
	return refusal, nil
}
