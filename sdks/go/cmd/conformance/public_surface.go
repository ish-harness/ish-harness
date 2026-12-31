package main

// public_surface.go: the `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes.

import (
	"encoding/json"
	"errors"
	"fmt"
	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	iserrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func publicSurface(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	switch testCase["probe"] {
	case "refused_with_a_wait":
		return refusedWithAWait()
	case "fleet_store_warnings":
		return fleetStoreWarnings(simpleStorage(testCase))
	case "run_claim":
		return runClaim()
	case "pulls":
		return pulls()
	case "cancelled_calls":
		return cancelledCalls()
	case "model_settings":
		return modelSettings()
	case "debug_text_pairs":
		return debugTextPairs()
	case "duplicate_function_names":
		return duplicateFunctionNames()
	case "storage_without_close":
		return storageWithoutClose()
	case "handler_errors":
		return handlerErrors()
	case "lone_surrogate": // a Go string holds no surrogate
		return loneSurrogate()
	case "failing_storage_close":
		return failingStorageClose()
	case "configuration_calls_nothing":
		return configurationCallsNothing()
	}
	return nil, fmt.Errorf("no probe %v", testCase["probe"])
}

func duplicateFunctionNames() (map[string]any, error) {
	listing := map[string]any{"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
	run := ish.Tool{Name: "run", Description: "Run.", Parameters: "prompt: string", Function: func(map[string]any, *ish.Cancellation) (any, error) { return "done", nil }}
	worker := ish.Subagent{Name: "worker", Description: "Works.", Function: func(map[string]any, *ish.Cancellation) (any, error) { return "done", nil }}
	refusal := func(err error) any {
		var failure interface{ Code() *string }
		if errors.As(err, &failure) {
			return []any{failure.Code(), err.Error()}
		}
		return nil
	}
	server, err := ish.NewMcpServer(ish.McpServerOptions{})
	if err != nil {
		return nil, err
	}
	_, mcp := server.Handle(listing, []ish.Tool{run, run})
	listed, err := server.Handle(listing, []ish.Tool{run})
	if err != nil {
		return nil, err
	}
	registered, err := json.Marshal(listed)
	if err != nil {
		return nil, err
	}
	var tools struct {
		Result struct {
			Tools []any `json:"tools"`
		} `json:"result"`
	}
	if err := json.Unmarshal(registered, &tools); err != nil {
		return nil, err
	}
	_, http := ish.NewHttpServer([]ish.Tool{run, run}, ish.HttpServerOptionsInit{})
	_, fleet := ish.NewFleet([]ish.Subagent{worker, worker}, ish.FleetOptions{})
	named := worker
	named.Name = "__ish_cancel"
	_, reserved := ish.NewFleet([]ish.Subagent{named}, ish.FleetOptions{})
	router, err := ish.NewA2aRouter(ish.A2aRouterOptions{})
	if err != nil {
		return nil, err
	}
	_, a2a := router.Send(types.A2aMessageInput{Sender: "client", Recipient: "run", Payload: map[string]any{}}, []ish.Tool{run, run})
	return map[string]any{"a2a_router": refusal(a2a), "reserved_subagent": refusal(reserved), "http_server": refusal(http), "fleet": refusal(fleet), "mcp_server": refusal(mcp), "registered_after": len(tools.Result.Tools)}, nil
}

func storageWithoutClose() (map[string]any, error) {
	store, err := ish.NewPersistence(ish.PersistenceOptions{Storage: func(types.StorageRequest) (any, error) { return map[string]any{}, nil }})
	if err != nil {
		return nil, err
	}
	if err := store.Close(); err != nil {
		return nil, err
	}
	answer := map[string]any{}
	var failure interface{ Code() *string }
	if _, failed := store.Flush(); errors.As(failed, &failure) {
		answer["after_close"] = failure.Code()
	}
	if err := store.Close(); err != nil {
		return nil, err
	}
	answer["closed_again"] = true
	return answer, nil
}

func failingStorageClose() (map[string]any, error) {
	closes := 0
	store, err := ish.NewPersistence(ish.PersistenceOptions{
		Storage: func(types.StorageRequest) (any, error) { return map[string]any{}, nil },
		StorageClose: func() error {
			closes++
			return errors.New("disk close failed")
		},
	})
	if err != nil {
		return nil, err
	}
	answer := map[string]any{}
	var failure interface{ Code() *string }
	if failed := store.Close(); errors.As(failed, &failure) {
		answer["code"], answer["message"] = failure.Code(), failed.Error()
	}
	if _, failed := store.Flush(); errors.As(failed, &failure) {
		answer["after_close"] = failure.Code()
	}
	if err := store.Close(); err != nil {
		return nil, err
	}
	answer["closed_again"], answer["close_calls"] = true, closes
	return answer, nil
}

type noMessage struct{}

func (noMessage) Error() string { return "" }

// handlerErrors fails the model function of a run with errors of the host's making.
func handlerErrors() (map[string]any, error) {
	raising := func(failure error) error {
		model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
			return types.ModelResponse{}, failure
		}
		_, err := ish.Agent{ModelHandler: model}.Run("x")
		return err
	}
	code := "interrupted"
	var mistyped *iserrors.InterruptedError
	if err := raising(iserrors.NewError("host refused", &code, map[string]any{"stop_reason": 7, "extra": "x"}, nil)); !errors.As(err, &mistyped) {
		return nil, fmt.Errorf("the mistyped error: %v", err)
	}
	held := a_details(mistyped)
	kept := []any{}
	for _, name := range []string{"extra", "stop_reason"} {
		if _, sent := held[name]; sent {
			kept = append(kept, name)
		}
	}
	// the run of the error whose message cannot be read, which Go has no form for
	unreadable := "job_not_found"
	_ = raising(iserrors.NewError("", &unreadable, map[string]any{"job_id": "job-7"}, nil))
	unnamed := raising(noMessage{})
	return map[string]any{
		"mistyped": map[string]any{"code": mistyped.Code(), "details": kept},
		// an error's JSON is read from its own fields: none of the SDK's has a message that cannot be read
		"unreadable": "no_such_form",
		"no_message": map[string]any{"named": strings.Contains(unnamed.Error(), "noMessage")},
	}, nil
}

// loneSurrogate sends the requests of the probe's four runs; a Go string holds no surrogate, so no result has a form. The first
// run's prompt goes to Rust as its escaped text, which is all the others hand it.
func loneSurrogate() (map[string]any, error) {
	if _, err := rawCall("agent.request.layer", core.Raw(`"\ud800"`)); err == nil {
		return nil, errors.New("Rust took a lone surrogate")
	}
	answer := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{Content: new("ok")}, nil
	}
	callTheTool := func(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
		if request.Messages[len(request.Messages)-1].Role == "tool" {
			return types.ModelResponse{Content: new("done")}, nil
		}
		return types.ModelResponse{ToolCalls: &[]types.ToolCall{{ID: "call_1", Name: "look", Arguments: map[string]any{"a": "1"}}}}, nil
	}
	fail := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{}, errors.New("failed")
	}
	look := ish.Tool{Name: "look", Description: "Looks.", Parameters: "a: string", Function: func(map[string]any, *ish.Cancellation) (any, error) { return "ok", nil }}
	_, _ = ish.Agent{ModelHandler: answer}.Run("x")
	_, _ = ish.Agent{ModelHandler: callTheTool, Tools: []ish.Tool{look}}.Run("x")
	_, _ = ish.Agent{ModelHandler: fail}.Run("x")
	return map[string]any{"request": "no_such_form", "model_answer": "no_such_form", "tool_result": "no_such_form", "handler_message": "no_such_form"}, nil
}

func debugTextPairs() (map[string]any, error) {
	answer := types.AgentRequestLayerResponse{Request: []any{map[string]any{"name": "conformance-name", "value": "conformance-value"}}}
	text := fmt.Sprintf("%+v", answer)
	return map[string]any{"placeholder": strings.Contains(text, "<redacted>"), "name": strings.Contains(text, "conformance-name"), "value": strings.Contains(text, "conformance-value")}, nil
}

func modelSettings() (map[string]any, error) {
	codeOf := func(err error) any {
		var failure interface{ Code() *string }
		if errors.As(err, &failure) {
			return failure.Code()
		}
		return nil
	}
	system := func(text string) []types.ChatMessage {
		return []types.ChatMessage{{Role: "system", Content: &[]types.ContentPart{types.TextPart{Type: "text", Text: text}}}}
	}
	const name = "openai_chat:gpt-4.1"
	tool := map[string]any{"name": "lookup", "description": "Look up a word", "parameters": map[string]any{"type": "object"}}
	model := ish.Model{Model: name, Messages: system("from the constructor"), Tools: []any{tool}}
	if _, err := model.Generate("first"); err != nil {
		return nil, err
	}
	if _, err := model.GenerateWith("second", types.ModelGenerateRequest{Messages: system("from the call")}); err != nil {
		return nil, err
	}
	// the provider answers after 20 seconds: only the constructor's timeout ends the call sooner
	started := time.Now()
	_, failed := ish.Model{Model: name, Timeout: new(0.5)}.Generate("ish-hang-until-cancelled")
	timeout := codeOf(failed)
	if time.Since(started) >= 15*time.Second {
		timeout = "late"
	}
	_, refused := ish.Model{Model: name, ModelConfig: map[string]any{"provider": "openai_chat", "name": "gpt-4.1"}}.Generate("third")
	return map[string]any{"timeout": timeout, "model_config": codeOf(refused)}, nil
}

func cancelledCalls() (map[string]any, error) {
	codeOf := func(err error) any {
		var failure interface{ Code() *string }
		if errors.As(err, &failure) {
			return failure.Code()
		}
		return nil
	}
	stopModel := must(ish.NewCancellation())
	timer := time.AfterFunc(500*time.Millisecond, func() { stopModel.Cancel() })
	defer timer.Stop()
	_, err := ish.Model{Model: "openai_chat:gpt-4.1"}.GenerateWith("ish-hang-until-cancelled", types.ModelGenerateRequest{Cancellation: stopModel})
	model := codeOf(err)

	stopRun := must(ish.NewCancellation())
	graph, err := ish.NewGraph(ish.GraphOptions{Entry: new("stop")})
	if err != nil {
		return nil, err
	}
	defer graph.Close()
	if _, err := graph.AddNode("stop", func(map[string]any, *ish.Cancellation) (any, error) {
		stopRun.Cancel()
		return map[string]any{}, nil
	}); err != nil {
		return nil, err
	}
	if _, err := graph.AddNode("after", func(map[string]any, *ish.Cancellation) (any, error) { return map[string]any{}, nil }); err != nil {
		return nil, err
	}
	if _, err := graph.AddEdge("stop", "after"); err != nil {
		return nil, err
	}
	if _, err := graph.AddEdge("after", "END"); err != nil {
		return nil, err
	}
	workflow, err := ish.NewWorkflow("cancelled-calls", ish.WorkflowOptions{})
	if err != nil {
		return nil, err
	}
	defer workflow.Close()
	_, err = workflow.RunGraphWith(graph, map[string]any{}, types.WorkflowGraphRunRequest{Cancellation: stopRun})
	return map[string]any{"model": model, "workflow": codeOf(err)}, nil
}

func refusedWithAWait() (map[string]any, error) {
	model := any(map[string]any{
		"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.Getenv("ISH_CONFORMANCE_MOCK_URL") + "/refusing",
		"api_key": "conformance-test-key", "retry_attempts": 1,
	})
	_, err := ish.Agent{ModelConfig: &model}.Run("x")
	var failure *iserrors.ModelFailureError
	if !errors.As(err, &failure) {
		return map[string]any{"code": nil}, err
	}
	return map[string]any{"code": failure.Code(), "retry_after_seconds": failure.Details.RetryAfterSeconds}, nil
}

func fleetStoreWarnings(folder string) (map[string]any, error) {
	results := map[string]any{}
	for key, name := range map[string]string{"private": "private.db", "linked": "fleet.db"} {
		fleet, err := ish.NewFleet(nil, ish.FleetOptions{DbPath: filepath.Join(folder, name)})
		if err != nil {
			return nil, err
		}
		defer fleet.Close()
		warnings, err := fleet.Warnings()
		if err != nil {
			return nil, err
		}
		codes := []any{}
		for _, warning := range warnings {
			codes = append(codes, warning.Code)
		}
		results[key] = codes
	}
	return results, nil
}

func runClaim() (map[string]any, error) {
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{})
	if err != nil {
		return nil, err
	}
	defer persistence.Close()
	prepare := func() (*ish.EvalRun, error) {
		return ish.Evaluation.PrepareRunWith([]types.EvalCase{{ID: new("a"), Input: "x"}}, types.EvalRunPrepareRequest{Persistence: persistence, RunID: new("run-1")})
	}
	abandoned, err := prepare()
	if err != nil {
		return nil, err
	}
	defer abandoned.Close()
	_, refused := prepare()
	store := types.EvalRunReleaseRequest{Persistence: persistence}
	released, err := ish.Evaluation.ReleaseRunClaimWith("run-1", store)
	if err != nil {
		return nil, err
	}
	again, err := ish.Evaluation.ReleaseRunClaimWith("run-1", store)
	if err != nil {
		return nil, err
	}
	next, err := prepare()
	if err != nil {
		return nil, err
	}
	return map[string]any{"claimed": refused != nil, "released": released.Released, "run_id": released.RunID, "released_again": again.Released, "prepared_again": true}, next.Close()
}

// configurationCallsNothing asks for the configuration of an agent with an own tool and model function, then runs it.
func configurationCallsNothing() (map[string]any, error) {
	called := []string{}
	model := func(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
		called = append(called, "model")
		if request.Messages[len(request.Messages)-1].Role == "tool" {
			return types.ModelResponse{Content: new("done")}, nil
		}
		calls := []types.ToolCall{{ID: "call_1", Name: "lookup_order", Arguments: map[string]any{"order": "A1"}}}
		return types.ModelResponse{ToolCalls: &calls}, nil
	}
	lookUp := func(arguments map[string]any, _ *ish.Cancellation) (any, error) {
		called = append(called, "lookup_order "+asString(arguments["order"]))
		return "shipped", nil
	}
	agent := ish.Agent{ModelHandler: model, Tools: []ish.Tool{{Name: "lookup_order", Description: "Look up an order by its number.",
		Parameters: "order: string", Function: lookUp}}}
	configuration, err := agent.Configuration()
	if err != nil {
		return nil, err
	}
	beforeTheRun := append([]string{}, called...)
	_, err = agent.Run("Find order A1.")
	return map[string]any{"tools": configuration.Tools, "models": configuration.Models, "called": beforeTheRun, "called_by_a_run": called}, err
}

// pulls cancels a pull that waits, then pulls twice at once and once more.
func pulls() (map[string]any, error) {
	gate := make(chan struct{})
	model := func(_ types.HostModelRequest, chunks *ish.ModelChunks) (types.ModelResponse, error) {
		failed := chunks.Send("a")
		<-gate
		return types.ModelResponse{Content: new("abcd")}, errors.Join(failed, chunks.Send("b"), chunks.Send("c"), chunks.Send("d"))
	}
	stream, err := ish.Agent{ModelHandler: model}.Stream("x")
	if err != nil {
		return nil, err
	}
	defer stream.Close()
	for event, err := stream.NextAsync().Wait(); event == nil || event.EventType != "token"; event, err = stream.NextAsync().Wait() {
		if event == nil {
			return nil, fmt.Errorf("the stream ended before its first token: %w", err)
		}
	}
	cancellation := must(ish.NewCancellation())
	waiting := stream.NextWithAsync(types.AgentStreamAdvanceRequest{Cancellation: cancellation})
	cancellation.Cancel()
	_, stopped := waiting.Wait()
	var refused interface{ Code() *string }
	if !errors.As(stopped, &refused) {
		return nil, fmt.Errorf("the cancelled pull: %w", stopped)
	}
	first, second := stream.NextAsync(), stream.NextAsync()
	close(gate)
	texts := []any{}
	for _, wait := range []func() (*types.StreamEvent, error){first.Wait, second.Wait, stream.Next} {
		event, err := wait()
		if event == nil {
			return nil, fmt.Errorf("a pull without an event: %w", err)
		}
		texts = append(texts, event.Data)
	}
	for _, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
	}
	response, err := stream.Result()
	return map[string]any{"cancelled": refused.Code(), "texts": texts, "content": response.Content}, err
}
