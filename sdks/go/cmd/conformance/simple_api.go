package main

// simple_api.go: the simple API (0.2.0) case kinds. The base run of a case with an `agent_definition` is
// Agent(agent_definition).run(user_prompt) through the public SDK, and each new case kind reports one `<kind>_results` object
// observed through the public surface (the case descriptions in cases.json say what each observes). Probe runs that must not
// reach the mock provider (its call count is asserted) use a host model function. Mirrors the Java and Python runners.

import (
	"context"
	"encoding/json"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strings"
	"sync"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	iserrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// simpleBaseResponse is the base run's response (the stream kinds compare against it).
var simpleBaseResponse *types.AgentRunResponse

// simpleNoClientResults is what the no_client scenario observed as the first calls of the process.
var simpleNoClientResults any

func simpleStorage(testCase map[string]any) string {
	if path := asString(testCase["storage_path"]); path != "" {
		return path
	}
	return os.Getenv("ISH_CONFORMANCE_STORAGE_DIR")
}

// simpleSubstitute replaces `$case:storage_path` in a definition member with the case's temporary directory.
func simpleSubstitute(value any, testCase map[string]any) any {
	switch typed := value.(type) {
	case string:
		return strings.ReplaceAll(typed, "$case:storage_path", simpleStorage(testCase))
	case []any:
		out := make([]any, len(typed))
		for i, item := range typed {
			out[i] = simpleSubstitute(item, testCase)
		}
		return out
	case map[string]any:
		out := make(map[string]any, len(typed))
		for k, item := range typed {
			out[k] = simpleSubstitute(item, testCase)
		}
		return out
	}
	return value
}

// simpleCode is {code, error_type} of err (both null when the call succeeded).
func simpleCode(err error) map[string]any {
	if err == nil {
		return map[string]any{"code": nil, "error_type": nil}
	}
	return map[string]any{"code": errorCode(err), "error_type": errorType(err)}
}

type simpleCalls struct {
	mu sync.Mutex
	n  int
}

func (c *simpleCalls) add() {
	c.mu.Lock()
	c.n++
	c.mu.Unlock()
}

func (c *simpleCalls) count() int {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.n
}

// simpleToolOf is a definition's tool entry: a Tool (async when `is_async`) whose function returns the entry's `result`.
func simpleToolOf(entry map[string]any, calls *simpleCalls) ish.Tool {
	result := entry["result"]
	isAsync, _ := entry["is_async"].(bool)
	return ish.Tool{
		Name:        asString(entry["name"]),
		Description: asString(entry["description"]),
		Parameters:  asString(entry["parameters"]),
		Function: func(map[string]any, *ish.Cancellation) (any, error) {
			calls.add()
			return result, nil
		},
		IsAsync: isAsync,
	}
}

// simpleWriteSkills writes the case's `skills` as SKILL.md files under `<storage_path>/skills/<name>/`.
func simpleWriteSkills(testCase map[string]any) error {
	for name, raw := range asMap(testCase["skills"]) {
		skill := asMap(raw)
		directory := filepath.Join(simpleStorage(testCase), "skills", name)
		if err := os.MkdirAll(directory, 0o755); err != nil {
			return err
		}
		content := "---\nname: " + name + "\ndescription: " + asString(skill["description"]) + "\n---\n" + asString(skill["body"])
		if err := os.WriteFile(filepath.Join(directory, "SKILL.md"), []byte(content), 0o644); err != nil {
			return err
		}
	}
	return nil
}

// simpleAgentOf is the Agent of the case's `agent_definition`: tools become Tools, a `context` member a Context (returned),
// the rest the Agent's own members. A host model function (when given) replaces the model.
func simpleAgentOf(testCase map[string]any, model any, calls *simpleCalls, hostModel *simpleScripted) (ish.Agent, *ish.Context, error) {
	definition := asMap(simpleSubstitute(testCase["agent_definition"], testCase))
	members := map[string]any{}
	var tools []ish.Tool
	var held *ish.Context
	for key, value := range definition {
		switch key {
		case "tools":
			for _, entry := range asSlice(value) {
				tools = append(tools, simpleToolOf(asMap(entry), calls))
			}
		case "context":
			var err error
			if held, err = ish.NewContext(ish.ContextOptions{}); err != nil {
				return ish.Agent{}, nil, err
			}
			for name, item := range asMap(asMap(value)["set"]) {
				if _, err := held.Set(name, item); err != nil {
					return ish.Agent{}, nil, err
				}
			}
		default:
			members[key] = value
		}
	}
	agent, err := viaJSON[ish.Agent](members)
	if err != nil {
		return agent, nil, err
	}
	agent.Tools = tools
	if held != nil {
		agent.Context = held
	}
	if hostModel != nil {
		agent.ModelHandler = hostModel.handle
	} else if model != nil {
		if text, ok := model.(string); ok {
			agent.Model = text
		} else {
			agent.ModelConfig = new(model)
		}
	}
	return agent, held, nil
}

func simplePrompt(testCase map[string]any) string {
	if prompt, ok := testCase["user_prompt"].(string); ok {
		return prompt
	}
	return "Return the expected response."
}

// simpleScripted is a host model function: the first call answers a call of `tool` (when given), every later one the
// text `ok`; it records each request's messages and offered tool names.
type simpleScripted struct {
	tool     string
	mu       sync.Mutex
	messages []any
	tools    [][]string
}

func (s *simpleScripted) handle(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	messages := request.Messages
	if messages == nil {
		messages = []types.ChatMessage{}
	}
	s.messages = append(s.messages, a_json(messages))
	names := []string{}
	for _, item := range request.Tools {
		names = append(names, simpleToolName(a_json(item)))
	}
	s.tools = append(s.tools, names)
	if s.tool != "" && len(s.messages) == 1 {
		return types.ModelResponse{ToolCalls: new([]types.ToolCall{{ID: "call_1", Name: s.tool, Arguments: map[string]any{"city": "x"}}})}, nil
	}
	return types.ModelResponse{Content: new("ok")}, nil
}

func simpleToolName(item any) string {
	m := asMap(item)
	if m == nil {
		return ""
	}
	if function := asMap(m["function"]); function != nil {
		return asString(function["name"])
	}
	return asString(m["name"])
}

// ---- hooks ----------------------------------------------------------------------------------------------------------

// simpleHasDefinition reports whether the case's base run is the simple API's Agent(agent_definition).run(user_prompt).
func simpleHasDefinition(testCase map[string]any) bool {
	return asMap(testCase["agent_definition"]) != nil
}

// simpleBaseRun is Agent(agent_definition).run(user_prompt) against the mock model; the response as JSON.
func simpleBaseRun(testCase map[string]any, model any) (map[string]any, error) {
	if err := simpleWriteSkills(testCase); err != nil {
		return nil, err
	}
	agent, held, err := simpleAgentOf(testCase, model, &simpleCalls{}, nil)
	if err != nil {
		return nil, err
	}
	if held != nil {
		// The case's own reference to a context it holds ends with the call; the agent only borrowed it.
		defer held.Close()
	}
	response, err := agent.Run(simplePrompt(testCase))
	if err != nil {
		return nil, err
	}
	simpleBaseResponse = &response
	return decodeRunResponse(&response, nil)
}

// simpleBeforeBaseRun runs the no_client scenario as the first calls of the process.
func simpleBeforeBaseRun(testCase map[string]any) {
	if asString(testCase["kind"]) != "no_client" {
		return
	}
	results, err := simpleNoClient(testCase)
	if err != nil {
		simpleNoClientResults = map[string]any{"error": err.Error(), "code": errorCode(err)}
		return
	}
	simpleNoClientResults = results
}

// simpleKindResults is `<kind>_results` for a simple-API case kind (nothing for any other kind). A probe failure is
// reported as {error, code} so the comparison shows it.
func simpleKindResults(client *IshClient, testCase map[string]any) map[string]any {
	kind := asString(testCase["kind"])
	if kind == "no_client" {
		return map[string]any{"no_client_results": simpleNoClientResults}
	}
	probe, ok := simpleKinds[kind]
	if !ok {
		return nil
	}
	results, err := probe(client, testCase)
	if err != nil {
		return map[string]any{kind + "_results": map[string]any{"error": err.Error(), "code": errorCode(err)}}
	}
	return map[string]any{kind + "_results": results}
}

var simpleKinds = map[string]func(*IshClient, map[string]any) (map[string]any, error){
	"agent_run_options":           runOptionsCoverage,
	"agent_run_host_overrides":    agentRunHostOverrides,
	"fleet_registered_order":      fleetRegisteredOrder,
	"fleet_drains_to_completed":   fleetCoverage,
	"wasi_module_bytes":           wasiBytesCoverage,
	"stream_result_early":         simpleStreamResultEarly,
	"agent_run_forms":             simpleAgentRunForms,
	"agent_stream_definition":     simpleAgentStreamDefinition,
	"async_tool_blocking_run":     simpleAsyncToolBlockingRun,
	"function_answers_later":      simpleFunctionAnswersLater,
	"agent_borrows_context":       simpleAgentBorrowsContext,
	"agent_skill_paths":           simpleAgentSkillPaths,
	"tool_skill_catalog":          simpleToolSkillCatalog,
	"eval_suite_store":            simpleEvalSuiteStore,
	"facade_required_positional":  simpleFacadeRequiredPositional,
	"facade_bare_result":          simpleFacadeBareResult,
	"mailbox_path":                simpleMailboxPath,
	"store_warnings":              simpleStoreWarnings,
	"public_surface":              publicSurface,
	"public_runs":                 simplePublicRuns,
	"side_effect_idempotency":     simpleSideEffectIdempotency,
	"workflow_run_graph":          simpleWorkflowRunGraph,
	"optional_function_option":    simpleOptionalFunctionOption,
	"first_use_error":             simpleFirstUseError,
	"filled_members":              simpleFilledMembers,
	"host_subagent_usage":         simpleHostSubagentUsage,
	"fleet_job_usage":             simpleFleetJobUsage,
	"stream_attempts":             simpleStreamAttempts,
	"chunk_refused":               simpleChunkRefused,
	"pinned_close":                simplePinnedClose,
	"sandbox_call_of_a_host_tool": simpleSandboxCallOfAHostTool,
	"function_less_host_values":   simpleFunctionLessHostValues,
	"sandbox_backend":             simpleSandboxBackend,
	"sandbox_backend_sessions":    simpleSandboxBackendSessions,
	"sandbox_container_options":   simpleSandboxContainerOptions,
}

// ---- the kinds --------------------------------------------------------------------------------------------------------

// simpleExportedNames are the exported top-level names of the public ish package, read from its sources.
func simpleExportedNames() map[string]bool {
	names := map[string]bool{}
	_, file, _, ok := runtime.Caller(0)
	if !ok {
		return names
	}
	directory := filepath.Join(filepath.Dir(file), "..", "..", "ish")
	packages, err := parser.ParseDir(token.NewFileSet(), directory, func(info os.FileInfo) bool {
		return !strings.HasSuffix(info.Name(), "_test.go")
	}, 0)
	if err != nil {
		return names
	}
	for _, pkg := range packages {
		for _, f := range pkg.Files {
			for name, object := range f.Scope.Objects {
				if ast.IsExported(name) {
					names[name] = object != nil
				}
			}
		}
	}
	return names
}

func simpleNoClient(testCase map[string]any) (map[string]any, error) {
	traceparent := asString(testCase["traceparent"])
	if traceparent == "" {
		traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
	}
	parsed, err := ish.Trace.Parse(traceparent)
	if err != nil {
		return nil, err
	}
	formatted, err := ish.Trace.Format(types.TraceParentFields{TraceID: parsed.Traceparent.TraceID, ParentID: parsed.Traceparent.ParentID,
		TraceFlags: new(parsed.Traceparent.TraceFlags)})
	if err != nil {
		return nil, err
	}
	sanitized, err := ish.Security.SanitizeWith("mail me at ann@example.com", types.SecuritySanitizeRequest{MaskPii: ref(true)})
	if err != nil {
		return nil, err
	}
	exported := simpleExportedNames()
	clientNames := []any{}
	for _, name := range []string{"Client", "ClientOptions", "IshClient", "IshClientOptions"} {
		if exported[name] {
			clientNames = append(clientNames, name)
		}
	}
	return map[string]any{
		"trace_id":               parsed.Traceparent.TraceID,
		"parent_id":              parsed.Traceparent.ParentID,
		"formatted_equals_input": traceparent == formatted,
		"email_masked":           !strings.Contains(sanitized, "ann@example.com"),
		"client_names_exported":  clientNames,
		// A code in the SDK's catalogue maps to a typed error; an uncatalogued one is the base IshError.
		"client_closed_in_error_codes": simpleCatalogued("client_closed"),
	}, nil
}

// simpleTraceRows are the rows (operation, request) of Rust's ABI trace.
func simpleTraceRows() [][2]string {
	path := os.Getenv("ISH_ABI_TRACE_FILE")
	if path == "" {
		return nil
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	var rows [][2]string
	for _, line := range strings.Split(string(data), "\n") {
		if line == "" {
			continue
		}
		operation, rest, _ := strings.Cut(line, "\t")
		rows = append(rows, [2]string{operation, rest})
	}
	return rows
}

// simpleRunRequestsSince are the agent.run requests Rust received since row `from` of the trace.
func simpleRunRequestsSince(from int) []string {
	rows := simpleTraceRows()
	out := []string{}
	for _, row := range rows[min(from, len(rows)):] {
		if row[0] == "agent.run" {
			out = append(out, row[1])
		}
	}
	return out
}

// simpleAgentRunForms: the public Agent.RunWith(prompt, options) and the request form below it (the runner's own agent.run
// request object with the same members), compared by the agent.run requests Rust received for the two runs.
func simpleAgentRunForms(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	runOptions := asMap(testCase["run_options"])
	publicModel, formModel := &simpleScripted{}, &simpleScripted{}
	agent, _, err := simpleAgentOf(testCase, nil, &simpleCalls{}, publicModel)
	if err != nil {
		return nil, err
	}
	var options types.AgentRunRequest
	if runOptions != nil {
		if options, err = viaJSON[types.AgentRunRequest](runOptions); err != nil {
			return nil, err
		}
	}
	before := len(simpleTraceRows())
	publicRun, err := agent.RunWith(simplePrompt(testCase), options)
	if err != nil {
		return nil, err
	}
	publicRequests := simpleRunRequestsSince(before)
	definition := asMap(testCase["agent_definition"])
	request := map[string]any{}
	for key, value := range definition {
		if key != "tools" {
			request[key] = value
		}
	}
	for key, value := range runOptions {
		request[key] = value
	}
	request["user_prompt"] = simplePrompt(testCase)
	var tools []ish.Tool
	for _, raw := range asSlice(definition["tools"]) {
		entry := asMap(raw)
		result := entry["result"]
		tools = append(tools, ish.Tool{Name: asString(entry["name"]), Description: asString(entry["description"]), Parameters: asString(entry["parameters"]),
			Function: func(map[string]any, *ish.Cancellation) (any, error) { return result, nil }})
	}
	before = len(simpleTraceRows())
	form, err := a_runAgent(context.Background(), request, a_handlers{Tools: tools, Model: formModel.handle}, false)
	if err != nil {
		return nil, err
	}
	formRequests := simpleRunRequestsSince(before)
	return map[string]any{
		"requests_equal_bytes":    len(publicRequests) > 0 && reflect.DeepEqual(publicRequests, formRequests),
		"content_equal":           publicRun.Content == asString(asMap(form)["content"]),
		"provider_messages_equal": reflect.DeepEqual(publicModel.messages, formModel.messages),
	}, nil
}

// simpleAgentStreamDefinition: the same definition streamed (over a host model answering as the mock does) against the
// base run's response.
func simpleAgentStreamDefinition(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	agent, _, err := simpleAgentOf(testCase, nil, &simpleCalls{}, &simpleScripted{})
	if err != nil {
		return nil, err
	}
	stream, err := agent.Stream(simplePrompt(testCase))
	if err != nil {
		return nil, err
	}
	events := []any{}
	for event, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
		events = append(events, event.EventType)
	}
	response, err := stream.Result()
	if err != nil {
		return nil, err
	}
	if err := stream.Close(); err != nil {
		return nil, err
	}
	ran := simpleBaseResponse
	return map[string]any{
		"event_types":       events,
		"result_content":    response.Content,
		"result_equals_run": ran != nil && response.Content == ran.Content && response.ToolCallsCount == ran.ToolCallsCount,
	}, nil
}

func simpleFirstToolName(testCase map[string]any) string {
	tools := asSlice(asMap(testCase["agent_definition"])["tools"])
	if len(tools) == 0 {
		return ""
	}
	return asString(asMap(tools[0])["name"])
}

func simpleAsyncToolBlockingRun(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	tool := simpleFirstToolName(testCase)
	blockingCalls, asyncCalls := &simpleCalls{}, &simpleCalls{}
	blocking, _, err := simpleAgentOf(testCase, nil, blockingCalls, &simpleScripted{tool: tool})
	if err != nil {
		return nil, err
	}
	_, runErr := blocking.Run(simplePrompt(testCase))
	refused := simpleCode(runErr)
	asynchronous, _, err := simpleAgentOf(testCase, nil, asyncCalls, &simpleScripted{tool: tool})
	if err != nil {
		return nil, err
	}
	response, err := asynchronous.RunAsync(simplePrompt(testCase)).Wait()
	if err != nil {
		return nil, err
	}
	refused["invoked"] = blockingCalls.count() > 0
	return map[string]any{
		"blocking":     refused,
		"asynchronous": map[string]any{"content": response.Content, "invoked": asyncCalls.count() > 0},
	}, nil
}

// simpleFunctionAnswersLater: a plain Tool whose function answers with a Future.
func simpleFunctionAnswersLater(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	agent := func(model *simpleScripted) ish.Agent {
		return ish.Agent{Name: new("assistant"), ModelHandler: model.handle, Tools: []ish.Tool{{Name: "get_weather", Description: "Current weather for a city.", Parameters: "city: string",
			Function: func(map[string]any, *ish.Cancellation) (any, error) {
				return core.Spawn(func() (string, error) { return "Sunny in x", nil }), nil
			}}}}
	}
	_, refused := agent(&simpleScripted{tool: "get_weather"}).Run(simplePrompt(testCase))
	model := &simpleScripted{tool: "get_weather"}
	response, err := agent(model).RunAsync(simplePrompt(testCase)).Wait()
	if err != nil {
		return nil, err
	}
	seen, err := json.Marshal(model.messages[len(model.messages)-1])
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"blocking":     simpleCode(refused),
		"asynchronous": map[string]any{"content": response.Content, "model_saw_result": strings.Contains(string(seen), "Sunny in x")},
	}, nil
}

func simpleAgentBorrowsContext(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	model := &simpleScripted{}
	agent, held, err := simpleAgentOf(testCase, nil, &simpleCalls{}, model)
	if err != nil {
		return nil, err
	}
	// The case's own reference to the context ends with the call; the run only borrowed it.
	defer held.Close()
	if _, err := agent.Run(simplePrompt(testCase)); err != nil {
		return nil, err
	}
	offered := len(model.tools) > 0 && len(model.tools[0]) > 0
	system := ""
	if len(model.messages) > 0 {
		for _, message := range asSlice(model.messages[0]) {
			if m := asMap(message); asString(m["role"]) == "system" {
				for _, part := range asSlice(m["content"]) {
					if p := asMap(part); asString(p["type"]) == "text" {
						system += asString(p["text"])
					}
				}
				break
			}
		}
	}
	var value any
	usable := true
	entry, err := held.Get("plan")
	if err != nil {
		usable = false
	} else if entry != nil {
		value = a_json(entry.Value)
	}
	return map[string]any{
		"host_value_visible_to_run":  strings.Contains(system, "plan"),
		"context_tool_names_offered": offered,
		"context_usable_after_run":   usable,
		"context_value_after_run":    value,
		"context_closed_by_run":      !usable,
	}, nil
}

// simpleAgentSkillPaths: there is no operation that counts the live handles of a kind, so the handle counts are not
// observable from a host (left null); the rest is observed through the public surface.
func simpleAgentSkillPaths(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	if err := simpleWriteSkills(testCase); err != nil {
		return nil, err
	}
	skills, err := ish.NewSkills()
	if err != nil {
		return nil, err
	}
	defer skills.Close()
	if err := skills.Register("host-skill", "---\nname: host-skill\ndescription: host\n---\nbody"); err != nil {
		return nil, err
	}
	first, second := &simpleScripted{}, &simpleScripted{}
	for _, model := range []*simpleScripted{first, second} {
		agent, _, err := simpleAgentOf(testCase, nil, &simpleCalls{}, model)
		if err != nil {
			return nil, err
		}
		if _, err := agent.Run(simplePrompt(testCase)); err != nil {
			return nil, err
		}
	}
	_, listErr := skills.List()
	fresh := false
	if len(second.tools) > 0 {
		offered := map[string]bool{}
		for _, name := range second.tools[0] {
			offered[name] = true
		}
		fresh = offered["activate_skill"] && offered["read_skill"] && offered["search_skills"]
	}
	return map[string]any{
		"second_run_builds_fresh_catalog":    fresh,
		"host_skills_object_released_by_run": listErr != nil,
	}, nil
}

func simpleToolSkillCatalog(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	var tools []ish.Tool
	for _, name := range []string{"shut", "open"} {
		catalog, err := ish.NewSkills()
		if err != nil {
			return nil, err
		}
		defer catalog.Close()
		if err := catalog.Register("deploy", "---\nname: deploy\ndescription: d\n---\nbody"); err != nil {
			return nil, err
		}
		if name == "open" {
			if _, err := catalog.Activate("deploy"); err != nil {
				return nil, err
			}
		}
		tools = append(tools, ish.Tool{Name: name, Description: name, Parameters: "city: string", RequiresSkill: new("deploy"), Skills: catalog,
			Function: func(map[string]any, *ish.Cancellation) (any, error) { return "x", nil }})
	}
	model := &simpleScripted{}
	agent := ish.Agent{Tools: tools, ModelHandler: model.handle}
	if _, err := agent.Run(simplePrompt(testCase)); err != nil {
		return nil, err
	}
	offered := map[string]bool{}
	for _, name := range model.tools[0] {
		offered[name] = true
	}
	return map[string]any{"shut_offered": offered["shut"], "open_offered": offered["open"]}, nil
}

func simpleEvalSuiteStore(_ *IshClient, _ map[string]any) (map[string]any, error) {
	store, err := ish.NewPersistence(ish.PersistenceOptions{Mode: new(types.WalModeMemory)})
	if err != nil {
		return nil, err
	}
	defer store.Close()
	cases := []types.EvalArtifactCase{{ID: "only", Observed: new(any(map[string]any{"content": "one"})),
		Expected: new(any(map[string]any{"expected_output_contains": "one"}))}}
	suite, err := ish.Evaluation.BuildSuiteWith(cases, types.EvalSuiteRequest{Persistence: store, RunID: new("suite-1")})
	if err != nil {
		return nil, err
	}
	stored, err := ish.Evaluation.LoadRunWith("suite-1", types.EvalRunGetRequest{Persistence: store})
	if err != nil {
		return nil, err
	}
	ids := func(results []types.CaseResult) []any {
		out := []any{}
		for _, result := range results {
			out = append(out, result.ID)
		}
		return out
	}
	var built, loaded []types.CaseResult
	if suite.Cases != nil {
		built = *suite.Cases
	}
	if stored != nil {
		loaded = stored.Cases
	}
	return map[string]any{"suite_case_ids": ids(built), "stored_case_ids": ids(loaded)}, nil
}

func simpleSandboxOf(testCase map[string]any) (*ish.Sandbox, error) {
	return ish.NewSandbox(ish.SandboxOptions{RootDir: new(simpleStorage(testCase))})
}

func simpleFacadeRequiredPositional(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	sandbox, err := simpleSandboxOf(testCase)
	if err != nil {
		return nil, err
	}
	defer sandbox.Close()
	_, writeErr := sandbox.WriteFile("notes.txt", "hello")
	if writeErr != nil {
		return nil, writeErr
	}
	read, err := sandbox.ReadFile("notes.txt")
	if err != nil {
		return nil, err
	}
	table, err := ish.NewObjectTable(ish.ObjectTableOptions{})
	if err != nil {
		return nil, err
	}
	defer table.Close()
	reference, err := table.Store("large tool output")
	if err != nil {
		return nil, err
	}
	text, err := table.Text(reference)
	if err != nil {
		return nil, err
	}
	masker, err := ish.NewSecretMasker(ish.SecretMaskerOptions{})
	if err != nil {
		return nil, err
	}
	defer masker.Close()
	if _, err := masker.Register("sk-live-123"); err != nil {
		return nil, err
	}
	masked, err := masker.Mask("key is sk-live-123")
	if err != nil {
		return nil, err
	}
	sendMailbox, err := ish.NewMailbox(ish.MailboxOptions{})
	if err != nil {
		return nil, err
	}
	defer sendMailbox.Close()
	_, sendErr := sendMailbox.Send("jobs", map[string]any{"id": 1})
	if sendErr != nil {
		return nil, sendErr
	}
	checkPolicy, err := ish.NewDataPolicy(ish.DataPolicyOptions{})
	if err != nil {
		return nil, err
	}
	defer checkPolicy.Close()
	allowed, err := checkPolicy.Check("fetch_page", "send_email")
	if err != nil {
		return nil, err
	}
	// The whole check answer, its unset members absent.
	check := map[string]any{}
	for key, value := range asMap(plain(allowed)) {
		if value != nil {
			check[key] = value
		}
	}
	return map[string]any{
		"write_file_ok":           writeErr == nil,
		"read_file":               read,
		"stored_text_round_trips": deref(text) == "large tool output",
		"mask_hides_secret":       !strings.Contains(masked, "sk-live-123"),
		"mailbox_send_ok":         sendErr == nil,
		"data_policy_check":       check,
	}, nil
}

func simpleTypeName(value any) string {
	if value == nil {
		return "none"
	}
	v := reflect.ValueOf(value)
	if v.Kind() == reflect.Pointer && v.IsNil() {
		return "none"
	}
	switch v.Kind() {
	case reflect.Bool:
		return "boolean"
	case reflect.String:
		return "string"
	case reflect.Int, reflect.Int64, reflect.Int32, reflect.Float64, reflect.Float32, reflect.Uint, reflect.Uint64:
		return "number"
	case reflect.Slice, reflect.Array:
		return "list"
	}
	return v.Type().String()
}

func simpleFacadeBareResult(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	// Every handle is closed when the case ends, as Rust's Drop and Python's reference counting do; the garbage
	// collector's timing never decides how many handle.close requests Rust receives.
	sandbox, err := simpleSandboxOf(testCase)
	if err != nil {
		return nil, err
	}
	defer sandbox.Close()
	blobs, err := ish.NewBlobTable(ish.BlobTableOptions{})
	if err != nil {
		return nil, err
	}
	defer blobs.Close()
	masker, err := ish.NewSecretMasker(ish.SecretMaskerOptions{})
	if err != nil {
		return nil, err
	}
	defer masker.Close()
	mailbox, err := ish.NewMailbox(ish.MailboxOptions{})
	if err != nil {
		return nil, err
	}
	defer mailbox.Close()
	if _, err := sandbox.WriteFile("notes.txt", "hello"); err != nil {
		return nil, err
	}
	stored, err := blobs.Store("report body")
	if err != nil {
		return nil, err
	}
	members := []string{}
	for key := range asMap(a_json(stored)) {
		if key != "extra" {
			members = append(members, key)
		}
	}
	sort.Strings(members)
	read, err := sandbox.ReadFile("notes.txt")
	if err != nil {
		return nil, err
	}
	masked, err := masker.Mask("abc")
	if err != nil {
		return nil, err
	}
	popped, err := mailbox.Pop()
	if err != nil {
		return nil, err
	}
	var poppedValue any
	if popped != nil {
		poppedValue = popped
	}
	return map[string]any{
		"read_file":          simpleTypeName(read),
		"mask":               simpleTypeName(masked),
		"mailbox_pop_empty":  simpleTypeName(poppedValue),
		"blob_store_members": members,
	}, nil
}

// simpleMailboxFamily is the operation family (events.mailbox or events.durable_mailbox) Rust received for action.
func simpleMailboxFamily(action func() error) (any, error) {
	before := len(simpleTraceRows())
	if err := action(); err != nil {
		return nil, err
	}
	rows := simpleTraceRows()
	for _, row := range rows[min(before, len(rows)):] {
		if strings.HasPrefix(row[0], "events.durable_mailbox.") {
			return "events.durable_mailbox", nil
		}
		if strings.HasPrefix(row[0], "events.mailbox.") {
			return "events.mailbox", nil
		}
	}
	return nil, nil
}

func simplePayloadOf(message *types.MailboxMessage) any {
	if message == nil {
		return nil
	}
	var value any
	if err := json.Unmarshal([]byte(message.Payload), &value); err != nil {
		return message.Payload
	}
	return value
}

// simpleStoreWarnings is the store_warnings probe: the codes Warnings() answers on each class that opens a store file, for
// a file ish made private and for one it could not (a link, whose target ish leaves as it is).
func simpleStoreWarnings(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	folder := simpleStorage(testCase)
	codes := func(warnings []types.Warning, err error) ([]any, error) {
		found := []any{}
		for _, warning := range warnings {
			found = append(found, warning.Code)
		}
		return found, err
	}
	results := map[string]any{}
	linked, err := ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(folder, "persistence.db")})
	if err != nil {
		return nil, err
	}
	defer linked.Close()
	changed, err := linked.Warnings()
	if err != nil {
		return nil, err
	}
	if len(changed) > 0 { // what is read is the caller's own: the next read is whole
		changed[0].Code = ""
	}
	if results["persistence_read_again"], err = codes(linked.Warnings()); err != nil {
		return nil, err
	}
	if results["persistence"], err = codes(linked.Warnings()); err != nil {
		return nil, err
	}
	private, err := ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(folder, "private.db")})
	if err != nil {
		return nil, err
	}
	defer private.Close()
	if results["persistence_private"], err = codes(private.Warnings()); err != nil {
		return nil, err
	}
	mailbox, err := ish.NewMailbox(ish.MailboxOptions{Path: new(filepath.Join(folder, "mailbox.db"))})
	if err != nil {
		return nil, err
	}
	defer mailbox.Close()
	if results["mailbox"], err = codes(mailbox.Warnings()); err != nil {
		return nil, err
	}
	server, err := ish.NewControlPlaneServer(ish.ControlPlaneServerOptions{
		Port: 0, Workspace: new(folder), DatabasePath: new("control.sqlite3"), AdminApiKey: new("conformance-admin-key-0123456789abcdef"),
	})
	if err != nil {
		return nil, err
	}
	defer server.Close()
	if results["control_plane"], err = codes(server.Warnings()); err != nil {
		return nil, err
	}
	return results, nil
}

func simpleMailboxPath(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	directory := simpleStorage(testCase)
	if err := os.MkdirAll(directory, 0o755); err != nil {
		return nil, err
	}
	path := filepath.Join(directory, "mailbox.db")
	memory, err := ish.NewMailbox(ish.MailboxOptions{})
	if err != nil {
		return nil, err
	}
	defer memory.Close()
	withoutPath, err := simpleMailboxFamily(func() error { _, err := memory.Send("jobs", map[string]any{"id": 1}); return err })
	if err != nil {
		return nil, err
	}
	if err := memory.Close(); err != nil {
		return nil, err
	}
	second, err := ish.NewMailbox(ish.MailboxOptions{})
	if err != nil {
		return nil, err
	}
	defer second.Close()
	again, err := second.Pop()
	if err != nil {
		return nil, err
	}
	if err := second.Close(); err != nil {
		return nil, err
	}
	durable, err := ish.NewMailbox(ish.MailboxOptions{Path: new(path)})
	if err != nil {
		return nil, err
	}
	defer durable.Close()
	withPath, err := simpleMailboxFamily(func() error { _, err := durable.Send("jobs", map[string]any{"id": 2}); return err })
	if err != nil {
		return nil, err
	}
	if _, err := durable.Send("jobs", map[string]any{"id": 3}); err != nil {
		return nil, err
	}
	if err := durable.Close(); err != nil {
		return nil, err
	}
	reopened, err := ish.NewMailbox(ish.MailboxOptions{Path: new(path)})
	if err != nil {
		return nil, err
	}
	defer reopened.Close()
	var popped [3]*types.MailboxMessage
	for i := range popped {
		if popped[i], err = reopened.Pop(); err != nil {
			return nil, err
		}
	}
	if err := reopened.Close(); err != nil {
		return nil, err
	}
	return map[string]any{
		"memory_survives_close":   again != nil,
		"durable_first_payload":   simplePayloadOf(popped[0]),
		"durable_second_payload":  simplePayloadOf(popped[1]),
		"durable_third_is_empty":  popped[2] == nil,
		"operations_without_path": withoutPath,
		"operations_with_path":    withPath,
	}, nil
}

func simpleSideEffectIdempotency(client *IshClient, _ map[string]any) (map[string]any, error) {
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{Mode: new(types.WalModeMemory)})
	if err != nil {
		return nil, err
	}
	defer persistence.Close()
	effect := &ish.SideEffect{Persistence: persistence}
	calls := &simpleCalls{}
	send := func(map[string]any, *ish.Cancellation) (any, error) {
		calls.add()
		return map[string]any{"sent": true}, nil
	}
	tier := types.SideEffectCapabilityTierStableIdempotency
	first, err := effect.Execute("intent-1", "step-1", "send_email", tier, send)
	if err != nil {
		return nil, err
	}
	again, err := effect.Execute("intent-1", "step-1", "send_email", tier, send)
	if err != nil {
		return nil, err
	}
	nextStep, err := effect.Execute("intent-1", "step-2", "send_email", tier, send)
	if err != nil {
		return nil, err
	}
	handle, err := core.HandleOf(persistence)
	if err != nil {
		return nil, err
	}
	stored, err := client.Invoke("persistence.intent.get", map[string]any{"handle": handle, "intent_id": "intent-1"})
	if err != nil {
		return nil, err
	}
	intent := stored
	if inner := asMap(stored["intent"]); inner != nil {
		intent = inner
	}
	return map[string]any{
		"first":          a_json(first),
		"again":          a_json(again),
		"next_step":      a_json(nextStep),
		"function_calls": calls.count(),
		"derived_key":    intent["idempotency_key"],
	}, nil
}

func simpleWorkflowRunGraph(_ *IshClient, _ map[string]any) (map[string]any, error) {
	var mu sync.Mutex
	called := []any{}
	step := func(name string) func(map[string]any, *ish.Cancellation) (any, error) {
		return func(map[string]any, *ish.Cancellation) (any, error) {
			mu.Lock()
			called = append(called, name)
			mu.Unlock()
			return map[string]any{"city": "Oslo", "days": 3}, nil
		}
	}
	graph, err := ish.NewGraph(ish.GraphOptions{Entry: new("plan")})
	if err != nil {
		return nil, err
	}
	defer graph.Close()
	for _, add := range []func() error{
		func() error { _, err := graph.AddNode("plan", step("plan")); return err },
		func() error { _, err := graph.AddNode("book", step("book")); return err },
		func() error { _, err := graph.AddEdge("plan", "book"); return err },
		func() error { _, err := graph.AddEdge("book", "END"); return err },
	} {
		if err := add(); err != nil {
			return nil, err
		}
	}
	validated, err := graph.Validate()
	if err != nil {
		return nil, err
	}
	tripOne, err := ish.NewWorkflow("trip-1", ish.WorkflowOptions{})
	if err != nil {
		return nil, err
	}
	defer tripOne.Close()
	response, err := tripOne.RunGraph(graph, map[string]any{"city": "Oslo"})
	if err != nil {
		return nil, err
	}
	broken, err := ish.NewGraph(ish.GraphOptions{Entry: new("plan")})
	if err != nil {
		return nil, err
	}
	defer broken.Close()
	if _, err := broken.AddNode("plan", step("plan")); err != nil {
		return nil, err
	}
	// As the Rust runner does: validate() reports (its answer is not read), and the run is always attempted and refused.
	_, unknownErr := broken.AddEdge("plan", "missing")
	if unknownErr == nil {
		_, _ = broken.Validate()
		tripTwo, err := ish.NewWorkflow("trip-2", ish.WorkflowOptions{})
		if err != nil {
			return nil, err
		}
		defer tripTwo.Close()
		_, unknownErr = tripTwo.RunGraph(broken, map[string]any{"city": "Oslo"})
	}
	unknownNodeError := map[string]any{"code": nil, "names_node": false}
	if unknownErr != nil {
		message := unknownErr.Error()
		if coded, ok := a_asCoded(unknownErr); ok {
			message = coded.Message()
		}
		unknownNodeError = map[string]any{"code": errorCode(unknownErr), "names_node": strings.Contains(message, "missing")}
	}
	workflowType := reflect.TypeOf(&ish.Workflow{})
	graphType := reflect.TypeOf(&ish.Graph{})
	parameterIsGraph := true
	for _, name := range []string{"RunGraph", "RunGraphWith", "RunGraphAsync", "RunGraphWithAsync"} {
		if method, ok := workflowType.MethodByName(name); ok {
			parameterIsGraph = parameterIsGraph && method.Type.NumIn() > 1 && method.Type.In(1) == graphType
		}
	}
	_, validateGraph := workflowType.MethodByName("ValidateGraph")
	_, build := graphType.MethodByName("Build")
	nodes := called
	if len(nodes) > 2 {
		nodes = nodes[:2]
	}
	var finalState any
	if state := a_json(response.State); state != nil {
		finalState = state
	}
	return map[string]any{
		"valid":                        validated.Valid,
		"nodes_called":                 nodes,
		"final_state":                  finalState,
		"run_graph_parameter_is_graph": parameterIsGraph,
		"validate_graph_on_workflow":   validateGraph,
		"build_is_public":              build,
		"unknown_node_error":           unknownNodeError,
	}, nil
}

// simpleStreamResultEarly: a stream of the definition over a host model that calls the definition's tool and then answers
// `ok` (so more than one event precedes `done`), and a second one closed after its first event.
func simpleStreamResultEarly(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	tool := simpleFirstToolName(testCase)
	agent, _, err := simpleAgentOf(testCase, nil, &simpleCalls{}, &simpleScripted{tool: tool})
	if err != nil {
		return nil, err
	}
	stream, err := agent.Stream(simplePrompt(testCase))
	if err != nil {
		return nil, err
	}
	_, beforeErr := stream.Result()
	if _, err := stream.Next(); err != nil {
		return nil, err
	}
	_, afterFirstErr := stream.Result()
	for _, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
	}
	done, err := stream.Result()
	if err != nil {
		return nil, err
	}
	second, err := stream.Result()
	if err != nil {
		return nil, err
	}
	if err := stream.Close(); err != nil {
		return nil, err
	}
	closingAgent, _, err := simpleAgentOf(testCase, nil, &simpleCalls{}, &simpleScripted{tool: tool})
	if err != nil {
		return nil, err
	}
	closing, err := closingAgent.Stream(simplePrompt(testCase))
	if err != nil {
		return nil, err
	}
	if _, err := closing.Next(); err != nil {
		return nil, err
	}
	if err := closing.Close(); err != nil {
		return nil, err
	}
	_, closedErr := closing.Result()
	return map[string]any{
		"before_first_pull": simpleCode(beforeErr),
		"after_first_event": simpleCode(afterFirstErr),
		"after_done":        map[string]any{"content": done.Content},
		"second_call_equal": reflect.DeepEqual(a_json(done), a_json(second)),
		"closed_early":      simpleCode(closedErr),
	}, nil
}

var simpleHostMembers = []string{"cancellation", "engine", "fallback", "status_lookup", "model_handler", "async_model_handler",
	"draft_model_handler", "on_event", "on_lifecycle", "on_tool_stage", "policy_handler", "persistence_hooks"}

func simpleSandboxCallOfAHostTool(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	secret := "correct-horse-battery"
	lines := strings.Repeat("found "+secret+" "+strings.Repeat("word ", 30)+"\n", 100)
	sandbox, err := simpleSandboxOf(testCase)
	if err != nil {
		return nil, err
	}
	defer sandbox.Close()
	if _, err := sandbox.WriteFile("log.txt", lines); err != nil {
		return nil, err
	}
	masker, err := ish.NewSecretMasker(ish.SecretMaskerOptions{KnownSecrets: []string{secret}})
	if err != nil {
		return nil, err
	}
	defer masker.Close()
	var mu sync.Mutex
	shown := ""
	look := func(map[string]any, *ish.Cancellation) (any, error) {
		found, err := sandbox.Grep("found")
		mu.Lock()
		defer mu.Unlock()
		shown = found
		return "looked", err
	}
	model := &simpleScripted{tool: "look"}
	agent := ish.Agent{
		Tools:        []ish.Tool{{Name: "look", Description: "Look.", Parameters: "city: string", Function: look}},
		ModelHandler: model.handle,
		SecretMasker: masker,
	}
	response, err := agent.Run(simplePrompt(testCase))
	if err != nil {
		return nil, err
	}
	mu.Lock()
	defer mu.Unlock()
	// the answer names the file with all of the output
	named := ""
	for _, word := range strings.FieldsFunc(shown, func(r rune) bool { return strings.ContainsRune(" \t\r\n\"'`[](),;", r) }) {
		if word = strings.TrimRight(word, "."); named == "" && strings.HasSuffix(word, ".out") {
			named = word
		}
	}
	stored, err := os.ReadFile(named)
	if err != nil {
		return nil, err
	}
	return map[string]any{
		"content":       response.Content,
		"secret_stored": strings.Contains(string(stored), secret),
		"masked_lines":  strings.Count(string(stored), "found "+strings.Repeat("*", len(secret))+" word"),
	}, nil
}

func simpleOptionalFunctionOption(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	before := len(simpleTraceRows())
	agent, _, err := simpleAgentOf(testCase, nil, &simpleCalls{}, &simpleScripted{})
	if err != nil {
		return nil, err
	}
	without, err := agent.Run(simplePrompt(testCase))
	if err != nil {
		return nil, err
	}
	uncancelled, err := agent.RunWith(simplePrompt(testCase), types.AgentRunRequest{Cancellation: must(ish.NewCancellation())})
	if err != nil {
		return nil, err
	}
	cancelled := must(ish.NewCancellation())
	cancelled.Cancel()
	cancelledRun, cancelledErr := agent.RunWith(simplePrompt(testCase), types.AgentRunRequest{Cancellation: cancelled})
	if cancelledErr != nil {
		return nil, cancelledErr
	}
	var mu sync.Mutex
	invoked := 0
	optionPolicy, err := ish.NewDataPolicy(ish.DataPolicyOptions{})
	if err != nil {
		return nil, err
	}
	defer optionPolicy.Close()
	if _, err := optionPolicy.CheckWith("fetch_page", "send_email", types.DataPolicyEngineCheckRequest{
		Engine: func(map[string]any, *ish.Cancellation) (any, error) {
			mu.Lock()
			invoked++
			mu.Unlock()
			return map[string]any{"allowed": true}, nil
		}}); err != nil {
		return nil, err
	}
	sent := map[string]bool{}
	rows := simpleTraceRows()
	for _, row := range rows[min(before, len(rows)):] {
		if row[0] != "agent.run" && row[0] != "agent.request.compose" && row[0] != "data_policy.engine.check" {
			continue
		}
		var request map[string]any
		if err := json.Unmarshal([]byte(row[1]), &request); err != nil {
			// a row may carry more than the request (tab-separated): take the first field
			first, _, _ := strings.Cut(row[1], "\t")
			if json.Unmarshal([]byte(first), &request) != nil {
				continue
			}
		}
		members := request
		if inner := asMap(request["request"]); inner != nil {
			members = inner
		}
		for _, key := range simpleHostMembers {
			if _, ok := members[key]; ok {
				sent[key] = true
			}
		}
	}
	names := []string{}
	for key := range sent {
		names = append(names, key)
	}
	sort.Strings(names)
	return map[string]any{
		"without_options":           map[string]any{"content": without.Content},
		"with_uncancelled":          map[string]any{"content": uncancelled.Content},
		"with_cancelled":            map[string]any{"stop_reason": string(cancelledRun.StopReason)},
		"function_option_invoked":   invoked > 0,
		"host_members_sent_to_rust": names,
	}, nil
}

// simpleNames is `member` when the error message names it, else the message.
func simpleNames(member string, err error) any {
	if err == nil {
		return nil
	}
	if strings.Contains(err.Error(), member) {
		return member
	}
	return err.Error()
}

// simpleRefusal is the code and message of the error a call was refused with; both null for none.
func simpleRefusal(err error) map[string]any {
	if err == nil {
		return map[string]any{"code": nil, "message": nil}
	}
	message := err.Error()
	if coded, ok := a_asCoded(err); ok {
		message = coded.Message()
	}
	return map[string]any{"code": errorCode(err), "message": message}
}

func simpleFunctionLessHostValues(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	prompt := simplePrompt(testCase)
	model := &simpleScripted{tool: "minify"}
	minify := ish.Tool{Name: "minify", Description: "Minify.", Parameters: "city: string", Operation: new("schema.minify"),
		BasePayload: map[string]any{"schema": map[string]any{"type": "object", "title": "T"}}}
	if _, err := (ish.Agent{Tools: []ish.Tool{minify}, ModelHandler: model.handle}).Run(prompt); err != nil {
		return nil, err
	}
	bare := ish.Tool{Name: "bare", Description: "Bare.", Parameters: "city: string"}
	server, err := ish.NewMcpServer(ish.McpServerOptions{ServerName: "s", ServerVersion: "1"})
	if err != nil {
		return nil, err
	}
	defer server.Close()
	refused := func(agent ish.Agent) map[string]any {
		agent.ModelHandler = (&simpleScripted{}).handle
		_, err := agent.Run(prompt)
		return simpleRefusal(err)
	}
	var result any
	for _, message := range asSlice(model.messages[1]) {
		if asMap(message)["role"] == "tool" {
			result = asMap(message)["content"]
		}
	}
	_, mcpErr := server.Handle(map[string]any{"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, []ish.Tool{bare})
	return map[string]any{
		"operation_result": result,
		"tool":             refused(ish.Agent{Tools: []ish.Tool{bare}}),
		"workflow":         refused(ish.Agent{Workflows: []ish.Tool{bare}}),
		"subagent":         refused(ish.Agent{Subagents: []ish.Subagent{{Name: "helper", Description: "Helps."}}}),
		"mcp_server":       simpleRefusal(mcpErr),
	}, nil
}

func simpleFirstUseError(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	directory := simpleStorage(testCase)
	notADirectory := filepath.Join(directory, "not-a-directory")
	if err := os.MkdirAll(directory, 0o755); err != nil {
		return nil, err
	}
	if err := os.WriteFile(notADirectory, []byte("a regular file"), 0o644); err != nil {
		return nil, err
	}
	// Handles are created at construction: a missing source and a root directory that is a file fail there, with Rust's invalid_argument.
	index, indexErr := ish.NewDocumentIndex("", ish.DocumentIndexOptions{})
	if indexErr == nil {
		defer index.Close()
	}
	sandbox, sandboxErr := ish.NewSandbox(ish.SandboxOptions{RootDir: new(notADirectory)})
	if sandboxErr == nil {
		defer sandbox.Close()
	}
	agent := ish.Agent{Model: "openai:gpt-4o", ModelConfig: new(any(map[string]any{"provider": "openai_chat", "name": "gpt-4o"}))}
	agentErr := agent.Validate()
	return map[string]any{
		"document_index": map[string]any{"constructed": indexErr == nil, "code": simpleCode(indexErr)["code"], "message_names": simpleNames("source", indexErr)},
		"sandbox":        map[string]any{"constructed": sandboxErr == nil, "code": simpleCode(sandboxErr)["code"], "message_names": simpleNames("root_dir", sandboxErr)},
		"agent_validate": map[string]any{"code": simpleCode(agentErr)["code"], "message_names": simpleNames("model_config", agentErr)},
	}, nil
}

// simpleCatalogued reports whether code is in the SDK's error catalogue (it maps to a typed error, not the base error).
func simpleCatalogued(code string) bool {
	// A catalogued code has its own error type; any other code is the base error.
	_, plain := iserrors.NewError("", &code, nil, nil).(*iserrors.Error)
	return !plain
}

// simpleFilledMembers is "a filled member is never shown": every case of filled_members.json (the only input; nothing per type here). The
// sample is decoded as the type through encoding/json, then every printed and serialised form Go offers is produced; none may hold a
// sentinel and no listing of the struct's fields may name a filled key.
func simpleFilledMembers(_ *IshClient, _ map[string]any) (map[string]any, error) {
	path := os.Getenv("ISH_CONFORMANCE_FILLED_MEMBERS")
	if path == "" {
		return nil, fmt.Errorf("ISH_CONFORMANCE_FILLED_MEMBERS names the filled_members.json data file")
	}
	text, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var data struct {
		Cases []struct {
			Type      string          `json:"type"`
			Filled    []string        `json:"filled"`
			Sentinels []string        `json:"sentinels"`
			Sample    json.RawMessage `json:"sample"`
		} `json:"cases"`
	}
	if err := json.Unmarshal(text, &data); err != nil {
		return nil, err
	}
	failures := []any{}
	for _, entry := range data.Cases {
		newValue, ok := filledTypes[entry.Type]
		if !ok {
			failures = append(failures, entry.Type+" has no Go type in the runner's registry")
			continue
		}
		value := newValue()
		if err := json.Unmarshal(entry.Sample, value); err != nil {
			return nil, fmt.Errorf("%s: %w", entry.Type, err)
		}
		marshalled, err := json.Marshal(value)
		if err != nil {
			return nil, err
		}
		forms := map[string]string{
			"fmt %v":       fmt.Sprintf("%v", value),
			"fmt %+v":      fmt.Sprintf("%+v", value),
			"fmt %#v":      fmt.Sprintf("%#v", value),
			"json.Marshal": string(marshalled),
		}
		fields := []string{}
		for _, field := range reflect.VisibleFields(reflect.TypeOf(value).Elem()) {
			fields = append(fields, field.Name, strings.ToLower(field.Name), field.Tag.Get("json"))
		}
		for index, key := range entry.Filled {
			sentinel := entry.Sentinels[index]
			for form, rendered := range forms {
				if strings.Contains(rendered, sentinel) {
					failures = append(failures, entry.Type+"."+key+" is shown in "+form)
				}
			}
			camel := strings.ReplaceAll(strings.Title(strings.ReplaceAll(key, "_", " ")), " ", "")
			for _, field := range fields {
				if field == camel || strings.HasPrefix(field, key+",") || field == key {
					failures = append(failures, entry.Type+"."+key+" is shown in struct fields")
					break
				}
			}
		}
	}
	sort.Slice(failures, func(i, j int) bool { return failures[i].(string) < failures[j].(string) })
	return map[string]any{"cases_run": len(data.Cases), "failures": failures}, nil
}
