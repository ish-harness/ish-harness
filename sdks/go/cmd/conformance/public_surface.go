package main

// public_surface.go: the `public_surface` cases: each `probe` calls one part of the public surface; cases.json says what each observes.

import (
	"errors"
	"fmt"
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
	case "configuration_calls_nothing":
		return configurationCallsNothing()
	}
	return nil, fmt.Errorf("no probe %v", testCase["probe"])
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
	stopModel := ish.NewCancellation()
	timer := time.AfterFunc(500*time.Millisecond, stopModel.Cancel)
	defer timer.Stop()
	_, err := ish.Model{Model: "openai_chat:gpt-4.1"}.GenerateWith("ish-hang-until-cancelled", types.ModelGenerateRequest{Cancellation: stopModel})
	model := codeOf(err)

	stopRun := ish.NewCancellation()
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
		return ish.Evaluation.PrepareRunWith([]types.EvalCase{{ID: new("a"), Input: "x"}}, types.EvalRunPrepareRequest{Persistence: persistence, RunID: "run-1"})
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
	cancellation := ish.NewCancellation()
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
