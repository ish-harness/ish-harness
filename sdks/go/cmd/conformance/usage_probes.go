package main

import (
	"errors"
	"fmt"
	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"sync"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// usageReply is a host model answer that reports its own prompt tokens (no completion tokens, so total equals prompt).
func usageReply(content *string, promptTokens int, toolCall *types.ToolCall) types.ModelResponse {
	reply := types.ModelResponse{PromptTokens: &promptTokens, CompletionTokens: new(0)}
	if toolCall != nil {
		reply.ToolCalls = &[]types.ToolCall{*toolCall}
	} else {
		reply.Content = content
	}
	return reply
}

// usageError is the failure a nested run records: its code and the total_tokens of its details (null when absent).
func usageError(err error) map[string]any {
	var total any
	if details := a_json(a_details(err)); details != nil {
		total = asMap(details)["total_tokens"]
	}
	return map[string]any{"ok": false, "code": errorCode(err), "total_tokens": total}
}

// usageParentRun: the parent delegates once to the host subagent `reviewer` (10 prompt tokens), then answers (10); the
// subagent's function runs the child as its own Agent with the forwarded `delegation` (7).
func usageParentRun(configure func(*ish.Agent)) map[string]any {
	var mu sync.Mutex
	child := map[string]any{}
	reviewer := func(args map[string]any, _ *ish.Cancellation) (any, error) {
		agent := ish.Agent{Name: new("reviewer"), Delegation: args["delegation"],
			ModelHandler: func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
				return usageReply(new("child done"), 7, nil), nil
			}}
		result, err := agent.Run(asString(args["prepared_prompt"]))
		mu.Lock()
		defer mu.Unlock()
		if err != nil {
			for key, value := range usageError(err) {
				child[key] = value
			}
			return nil, err
		}
		child["ok"] = true
		child["prompt_tokens"] = result.PromptTokens
		return result.Content, nil
	}
	calls := 0
	parent := ish.Agent{Subagents: []ish.Subagent{{Name: "reviewer", Description: "Reviews", Function: reviewer}},
		ModelHandler: func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
			mu.Lock()
			calls++
			first := calls == 1
			mu.Unlock()
			if first {
				return usageReply(nil, 10, &types.ToolCall{ID: "call_1", Name: "task",
					Arguments: map[string]any{"subagent_name": "reviewer", "prompt": "Review"}}), nil
			}
			return usageReply(new("parent done"), 10, nil), nil
		}}
	configure(&parent)
	result, err := parent.Run("Review the API")
	mu.Lock()
	defer mu.Unlock()
	if err != nil {
		return map[string]any{"error_code": errorCode(err), "child": child}
	}
	return map[string]any{"content": result.Content, "prompt_tokens": result.PromptTokens, "total_tokens": result.TotalTokens, "child": child}
}

// simpleHostSubagentUsage: a host subagent's run counts in the delegating run's totals, and the delegating run's budget bounds it.
func simpleHostSubagentUsage(_ *IshClient, _ map[string]any) (map[string]any, error) {
	return map[string]any{
		"unbounded": usageParentRun(func(*ish.Agent) {}),
		"bounded": usageParentRun(func(agent *ish.Agent) {
			agent.MaxTotalTokens = new(15)
			agent.OnBudgetExceeded = new(types.BudgetExitPolicyRaise)
		}),
	}, nil
}

// usageCounts is the four token counts of a usage object (null when there is none).
func usageCounts(counts *types.UsageCounts) any {
	if counts == nil {
		return nil
	}
	return map[string]any{"prompt_tokens": counts.PromptTokens, "completion_tokens": counts.CompletionTokens,
		"reasoning_tokens": counts.ReasoningTokens, "total_tokens": counts.TotalTokens}
}

func usageJob(job *types.AsyncJob) map[string]any {
	out := map[string]any{"status": nil, "result": nil, "total": nil, "in_launching_run": nil}
	if job == nil {
		return out
	}
	out["status"] = job.Status
	if job.Result != nil {
		out["result"] = *job.Result
	}
	if job.Usage != nil {
		out["total"] = usageCounts(&job.Usage.Total)
		out["in_launching_run"] = usageCounts(&job.Usage.InLaunchingRun)
	}
	return out
}

// simpleFleetJobUsage: a fleet job whose function runs two nested runs with the job's `delegation` (7, then 5 prompt
// tokens), launched outside any run and launched by a run (its launch_subagent tool).
func simpleFleetJobUsage(client *IshClient, tc map[string]any) (map[string]any, error) {
	// newWorker is the job's function: its first nested run signals firstDone; when gated, the second waits for parentReturned.
	var carriedMutex sync.Mutex
	var carried map[string]any // the delegation the last job received, without its usage scope
	newWorker := func(firstDone, parentReturned chan struct{}, gated bool) ish.Subagent {
		var once sync.Once
		model := func(tokens int) func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
			return func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
				return usageReply(new(fmt.Sprintf("part of %d", tokens)), tokens, nil), nil
			}
		}
		return ish.Subagent{Name: "worker", Description: "Works", Function: func(args map[string]any, _ *ish.Cancellation) (any, error) {
			prompt := asString(args["prompt"])
			delegation := asMap(args["delegation"])
			carriedMutex.Lock()
			carried = map[string]any{"depth": delegation["depth"], "max_depth": delegation["max_depth"], "chain": delegation["chain"]}
			carriedMutex.Unlock()
			if _, err := (ish.Agent{Name: new("worker"), ModelHandler: model(7), Delegation: args["delegation"]}).Run(prompt); err != nil {
				return nil, err
			}
			once.Do(func() { close(firstDone) })
			if gated {
				// the mock holds the launching run's last answer until this signal (case: wait_for_signal)
				if err := mockSignal("first_run_done"); err != nil {
					return nil, err
				}
				select {
				case <-parentReturned:
				case <-time.After(30 * time.Second):
				}
			}
			if _, err := (ish.Agent{Name: new("worker"), ModelHandler: model(5), Delegation: args["delegation"]}).Run(prompt); err != nil {
				return nil, err
			}
			return "job done", nil
		}}
	}
	drain := types.AsyncFleetDrainRequest{TimeoutSeconds: new(30.0)}

	outsideForm, err := func() (map[string]any, error) {
		fleet, err := ish.NewFleet([]ish.Subagent{newWorker(make(chan struct{}), make(chan struct{}), false)}, ish.FleetOptions{})
		if err != nil {
			return nil, err
		}
		defer fleet.Close()
		launched, err := fleet.Launch("worker", "work")
		if err != nil {
			return nil, err
		}
		if _, err := fleet.DrainWith(drain); err != nil {
			return nil, err
		}
		listed, err := fleet.List()
		if err != nil {
			return nil, err
		}
		jobID := ""
		if launched.Job != nil {
			jobID = launched.Job.JobID
		}
		got, err := fleet.Get(jobID)
		if err != nil {
			return nil, err
		}
		form := usageJob(got)
		form["listed_equals_get"] = len(listed) > 0 && reflect.DeepEqual(a_json(listed[0]), a_json(got))
		return form, nil
	}()
	if err != nil {
		return nil, err
	}

	insideForm, err := func() (map[string]any, error) {
		firstDone, parentReturned := make(chan struct{}), make(chan struct{})
		var returnOnce sync.Once
		release := func() { returnOnce.Do(func() { close(parentReturned) }) }
		fleet, err := ish.NewFleet([]ish.Subagent{newWorker(firstDone, parentReturned, true)}, ish.FleetOptions{})
		if err != nil {
			return nil, err
		}
		defer fleet.Close()
		defer release()
		handle, err := core.HandleOf(fleet)
		if err != nil {
			return nil, err
		}
		defs, err := (&IshClient{}).Invoke("async_fleet.tool_definitions", map[string]any{"handle": handle})
		if err != nil {
			return nil, err
		}
		var launch any
		for _, tool := range asSlice(asMap(defs)["tools"]) {
			if asString(asMap(tool)["name"]) == "launch_subagent" {
				launch = tool
				break
			}
		}
		if launch == nil {
			return nil, errors.New("launch_subagent is not among the fleet's tool definitions")
		}
		modelConfig := map[string]any{"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.Getenv("ISH_CONFORMANCE_MOCK_URL"), "api_key": "conformance-test-key"}
		// the run is the SDK's Agent, as in every SDK's runner (not a raw call)
		answer, err := client.Invoke("agent.run", map[string]any{"name": "lead", "max_depth": 2, "user_prompt": simplePrompt(tc), "model_config": modelConfig, "tools": []any{launch}})
		if err != nil {
			return nil, err
		}
		run := asMap(answer)
		firstFinishedInRun := false
		select {
		case <-firstDone:
			firstFinishedInRun = true
		default:
		}
		release()
		if _, err := fleet.DrainWith(drain); err != nil {
			return nil, err
		}
		jobs, err := fleet.List()
		if err != nil {
			return nil, err
		}
		var job *types.AsyncJob
		if len(jobs) > 0 {
			job = &jobs[0]
		}
		form := usageJob(job)
		form["parent_prompt_tokens"] = run["prompt_tokens"]
		form["parent_content"] = run["content"]
		form["first_run_finished_while_parent_ran"] = firstFinishedInRun
		carriedMutex.Lock()
		form["delegation"] = carried
		carriedMutex.Unlock()
		return form, nil
	}()
	if err != nil {
		return nil, err
	}
	return map[string]any{"launched_outside_a_run": outsideForm, "launched_by_a_run": insideForm}, nil
}

// simpleStreamAttempts: Agent.stream over the mock (the case's provider), whose first streamed answer fails with a retryable
// error after one chunk and whose retry answers: the token, reasoning and stream_retry events with their attempt.
func simpleStreamAttempts(_ *IshClient, tc map[string]any) (map[string]any, error) {
	provider, model := "anthropic", "claude-3-5-sonnet"
	if value, ok := tc["provider"]; ok && value != nil {
		provider = asString(value)
	}
	if value, ok := tc["root_model"]; ok && value != nil {
		model = asString(value)
	}
	agent := ish.Agent{ModelConfig: map[string]any{"provider": provider, "name": model,
		"base_url": os.Getenv("ISH_CONFORMANCE_MOCK_URL"), "api_key": "conformance-test-key"}}
	stream, err := agent.Stream(simplePrompt(tc))
	if err != nil {
		return nil, err
	}
	defer stream.Close()
	events := []any{}
	var content any
	for {
		event, err := stream.Next()
		if err != nil {
			return nil, err
		}
		if event == nil {
			break
		}
		var attempt any
		if event.Attempt != nil {
			attempt = *event.Attempt
		}
		data := a_json(event.Data)
		switch event.EventType {
		case "token", "reasoning":
			events = append(events, map[string]any{"event_type": event.EventType, "data": data, "attempt": attempt})
		case "stream_retry":
			fields := asMap(data)
			events = append(events, map[string]any{"event_type": event.EventType, "attempt": attempt,
				"data": map[string]any{"attempt": fields["attempt"], "reason": fields["reason"], "status": fields["status"]}})
		case "done":
			if fields, ok := data.(map[string]any); ok {
				content = fields["content"]
			}
		}
	}
	return map[string]any{"events": events, "content": content}, nil
}

// simpleChunkRefused: a host model function keeps its chunk sender and answers; a chunk sent after the run ended is refused
// with chunk_refused, details {status, reason}.
func simpleChunkRefused(_ *IshClient, _ map[string]any) (map[string]any, error) {
	var mu sync.Mutex
	var kept []*ish.ModelChunks
	agent := ish.Agent{ModelHandler: func(_ types.HostModelRequest, chunks *ish.ModelChunks) (types.ModelResponse, error) {
		mu.Lock()
		kept = append(kept, chunks)
		mu.Unlock()
		if err := chunks.Send("on time"); err != nil {
			return types.ModelResponse{}, err
		}
		return types.ModelResponse{Content: new("done")}, nil
	}}
	result, err := agent.Run("go")
	if err != nil {
		return nil, err
	}
	mu.Lock()
	sender := kept[0]
	mu.Unlock()
	if sendErr := sender.Send("too late"); sendErr != nil {
		var details any
		if fields, ok := a_json(a_details(sendErr)).(map[string]any); ok {
			details = map[string]any{"status": fields["status"], "reason": fields["reason"]}
		}
		return map[string]any{"content": result.Content, "code": errorCode(sendErr), "details": details}, nil
	}
	return map[string]any{"content": result.Content, "code": nil, "details": nil}, nil
}

// mockSignal tells the mock that a point was reached (a scripted answer with `wait_for_signal` waits for it) and waits for its answer.
func mockSignal(name string) error {
	client := &http.Client{Timeout: 10 * time.Second}
	response, err := client.Get(os.Getenv("ISH_CONFORMANCE_MOCK_URL") + "/__signal/" + name)
	if err != nil {
		return err
	}
	defer response.Body.Close()
	_, err = io.Copy(io.Discard, response.Body)
	return err
}

// simplePinnedClose: an explicit Close() of a handle a live core object names (a Context the session's agent names) closes
// it at once, while the session is still open: a raw operation on it fails right after.
func simplePinnedClose(_ *IshClient, _ map[string]any) (_ map[string]any, closeErr error) {
	dir, err := os.MkdirTemp("", "ish-pinned-close-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(dir)
	modelConfig := map[string]any{"provider": "openai_chat", "name": "gpt-4.1", "base_url": os.Getenv("ISH_CONFORMANCE_MOCK_URL"), "api_key": "conformance-test-key"}
	store, err := ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(dir, "sessions.db")})
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, store)
	context, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		return nil, err
	}
	session, err := (ish.Agent{Name: new("conformance-session"), ModelConfig: modelConfig, Persistence: store, Context: context}).StartSession()
	if err != nil {
		return nil, err
	}
	defer closeInto(&closeErr, session)
	handle, err := core.HandleOf(context)
	if err != nil {
		return nil, err
	}
	if err := context.Close(); err != nil {
		return nil, err
	}
	after := map[string]any{"code": nil, "error": nil}
	if _, err := (&IshClient{}).Invoke("context.list", map[string]any{"handle": handle}); err != nil {
		message := err.Error()
		if ishErr, ok := errors.AsType[*isherrors.Error](err); ok {
			message = ishErr.Message()
		}
		after = map[string]any{"code": errorCode(err), "error": message}
	}
	return map[string]any{"context_after_close": after}, nil
}
