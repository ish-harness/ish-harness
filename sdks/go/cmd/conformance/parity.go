package main

// parity.go: the Go runner's probes of the forms every SDK has (stream and policy call forms on the Agent and the
// client, and sync and asynchronous handlers of every kind in blocking and asynchronous calls) and of the host values
// Rust refuses, through the generated SDK's public API only, as the Rust runner's probes compute them
// (sdks/conformance/rust/src/leftovers.rs).

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync/atomic"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// streamForms are the stream forms (blocking pull, async pull, blocking callback, async callback; events and SSE
// frames).
var streamForms = []string{"stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async",
	"stream_sse_to", "stream_sse_to_async"}

// agentStreamForms: every stream form on the Agent and on the client: one Rust pull stream.
func agentStreamForms() any {
	events := callForm("stream")
	frames := callForm("stream_sse")
	content := callForm("run")
	equal := true
	for _, form := range streamForms {
		want := events
		if strings.HasPrefix(form, "stream_sse") {
			want = frames
		}
		equal = equal && jsonEqual(callForm(form), want)
	}
	return map[string]any{
		"objects":         []any{"agent", "client"},
		"forms":           anys(streamForms),
		"content":         content,
		"event_types":     events,
		"sse_event_types": frames,
		"all_forms_equal": equal,
	}
}

// agentPolicyForms: run/stream with a policy, blocking and async, on the Agent and the client; the number of policy
// requests Rust makes in one run (literal arguments sanitized).
func agentPolicyForms() any {
	request := map[string]any{"user_prompt": "go", "tools": []any{a_tool("echo", "Echo a value")},
		"sanitize_literal_arguments": true}
	s := echoScript(allow)
	content := a_get(s.run(request), "data", "content")
	policyRequests := s.policyCount()
	streamed := echoScript(allow)
	result, _ := streamed.stream(request)
	return map[string]any{
		"objects":         []any{"agent", "client"},
		"forms":           []any{"run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"},
		"content":         content,
		"policy_requests": policyRequests,
		"all_forms_equal": jsonEqual(a_get(result, "data", "content"), content) || jsonEqual(result["content"], content),
		"lambda_kinds":    []any{"sync", "async"},
	}
}

// hostHandlerForms: every kind of host function, plain and asynchronous, in Run and in RunAsync: one run of an agent
// that calls it per cell. "done" only when the run answered and that function ran. The asynchronous form of
// OnLifecycle, PolicyHandler and PersistenceHooks is a function that answers with a Future.
func hostHandlerForms() any {
	kinds := []string{"tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"}
	out := map[string]any{"kinds": anys(kinds)}
	for _, kind := range kinds {
		cells := map[string]any{}
		for _, asynchronous := range []bool{false, true} {
			for _, blocking := range []bool{true, false} {
				cell := map[bool]string{false: "sync", true: "async"}[asynchronous] + "_in_" + map[bool]string{false: "async", true: "blocking"}[blocking]
				cells[cell] = handlerForm(kind, asynchronous, blocking)
			}
		}
		out[kind] = cells
	}
	return out
}

// handlerForm is one cell of hostHandlerForms.
func handlerForm(kind string, asynchronous, blocking bool) any {
	var ran, calls atomic.Int64
	answer := func(value any) func(map[string]any, *ish.Cancellation) (any, error) {
		return func(map[string]any, *ish.Cancellation) (any, error) {
			time.Sleep(time.Millisecond)
			ran.Add(1)
			return value, nil
		}
	}
	either := func(value any) (any, error) {
		if asynchronous {
			return core.Spawn(func() (any, error) { return answer(value)(nil, nil) }), nil
		}
		return answer(value)(nil, nil)
	}
	name := map[string]string{"tool": "echo", "policy": "echo", "workflow": "flow", "subagent": "task"}[kind]
	arguments := map[string]any{"value": "x"}
	if kind == "subagent" {
		arguments = map[string]any{"subagent_name": "helper", "prompt": "x"}
	}
	model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		if calls.Add(1) == 1 && name != "" {
			return types.ModelResponse{ToolCalls: new([]types.ToolCall{{ID: "call_1", Name: name, Arguments: arguments}})}, nil
		}
		return types.ModelResponse{Content: new("ok")}, nil
	}
	tool := func(name string, function func(map[string]any, *ish.Cancellation) (any, error), isAsync bool) ish.Tool {
		return ish.Tool{Name: name, Description: "Echo", Parameters: "value: string", Function: function, IsAsync: isAsync}
	}
	agent := ish.Agent{Model: "openai:x", ModelHandler: model}
	switch kind {
	case "tool":
		agent.Tools = []ish.Tool{tool("echo", answer("v"), asynchronous)}
	case "workflow":
		agent.Workflows = []ish.Tool{tool("flow", answer("v"), asynchronous)}
	case "subagent":
		agent.Subagents = []ish.Subagent{{Name: "helper", Description: "Help", Function: answer("v"), IsAsync: asynchronous}}
	case "model":
		counted := func(request types.HostModelRequest, chunks *ish.ModelChunks) (types.ModelResponse, error) {
			time.Sleep(time.Millisecond)
			ran.Add(1)
			return model(request, chunks)
		}
		if asynchronous {
			agent.ModelHandler, agent.AsyncModelHandler = nil, counted
		} else {
			agent.ModelHandler = counted
		}
	case "lifecycle":
		agent.OnLifecycle = func(types.LifecycleRequest) (any, error) { return either(nil) }
	case "policy":
		agent.Tools = []ish.Tool{tool("echo", func(map[string]any, *ish.Cancellation) (any, error) { return "v", nil }, false)}
		agent.SanitizeLiteralArguments = true
		agent.PolicyHandler = func(any) (any, error) { return either(true) }
	case "persistence":
		agent.PersistenceHooks = map[string]func(map[string]any, *ish.Cancellation) (any, error){
			"start_trace": func(map[string]any, *ish.Cancellation) (any, error) { return either(nil) },
		}
	}
	var response types.AgentRunResponse
	var err error
	if blocking {
		response, err = agent.Run("go")
	} else {
		response, err = agent.RunAsync("go").Wait()
	}
	if err != nil {
		if code, ok := a_envelope(nil, err)["code"].(string); ok {
			return code
		}
		return err.Error()
	}
	if content, _ := json.Marshal(response.Content); string(content) != `"ok"` {
		return fmt.Sprintf("content %s", content)
	}
	if ran.Load() == 0 {
		return "handler_not_run"
	}
	return "done"
}

// callableRequirements: what Rust answers when the host reports it was given no callable handler or generate function
// (operation host.value.require, rule callable); every SDK reports the same fact and raises this error.
func callableRequirements() any {
	refused := func(role string) any {
		out := a_call("host.value.require", map[string]any{"rule": "callable", "name": role, "kind": "null"})
		return map[string]any{"code": out["code"], "message": out["error"]}
	}
	return map[string]any{"handler": refused("handler"), "generate": refused("generate")}
}

// refusedHandlerNotice: a function that still runs when a blocking call refuses its request is told so once.
func refusedHandlerNotice() any {
	var told atomic.Int64
	woke, ended := make(chan struct{}, 9), make(chan struct{})
	hold := func(_ string, _ []byte, _ uint64, cancellation *core.Cancellation) core.Work {
		cancellation.OnCancel(func() { told.Add(1); woke <- struct{}{} })
		return core.Done(core.Spawn(func() (any, error) {
			select {
			case <-woke:
			case <-time.After(10 * time.Second):
			}
			close(ended)
			return nil, nil
		}), nil)
	}
	step := map[string]any{"handle": a_get(a_call("persistence.create", map[string]any{"mode": "memory"}), "data", "handle"),
		"workflow_id": "refused", "step_name": "hold", "step_key": "k", "input": map[string]any{}}
	_, err := core.RunEntryAs[any](nil, "ish_ffi_workflow_callback_step_run_completion", step, nil, map[string]core.Route{"hold": hold}, false, 0)
	<-ended
	return map[string]any{"code": a_envelope(nil, err)["code"], "told": told.Load()}
}

// hostArgumentChecks: what Rust answers when the host reports a value it cannot hand over (a wrong sandbox, a host
// provider given as a model, an option no primitive takes); every SDK reports the same facts and raises these errors.
func hostArgumentChecks() any {
	// The typed ModelConfig cannot name a member it does not have; Agent.ModelConfig takes a plain object too.
	agent := ish.Agent{ModelConfig: map[string]any{"provider": "openai_chat", "name": "m", "api_key": "test",
		"base_url": "http://127.0.0.1:1", "modle": 1}}
	_, failed := agent.Run("x")
	member := a_envelope(nil, failed)
	refused := func(op string, payload map[string]any) any {
		out := a_call(op, payload)
		return map[string]any{"code": out["code"], "message": out["error"]}
	}
	// what Python's and TypeScript's ModelConfig constructor asks Rust about a member it does not have
	refused("host.value.require", map[string]any{"rule": "object", "kind": "object", "name": "ModelConfig"})
	refused("host.options.validate", map[string]any{"kind": "model_config", "options": []any{"modle"}})
	return map[string]any{
		"sandbox_or_path": refused("host.value.require",
			map[string]any{"rule": "sandbox_or_path", "kind": "number", "matches": false}),
		"model_argument": refused("model.argument.check",
			map[string]any{"field": "model", "host_provider": true, "config": false}),
		"options": refused("host.options.validate",
			map[string]any{"kind": "host_subagent", "options": []any{"bogus"}}),
		"model_config_member": map[string]any{"code": member["code"], "message": member["error"]},
		"valid_text": refused("host.value.require",
			map[string]any{"rule": "callable", "kind": "null", "name": "na\u00efve \U0001F600 \"q\" \\ \t end"}),
		"invalid_text": invalidText(),
	}
}

// invalidText: a string a Go host holds that is not text (bytes that are not UTF-8) goes to Rust as it is, escaped, and Rust refuses it with
// its own invalid_argument: no SDK replaces it with U+FFFD.
func invalidText() any {
	rule, kind, name := "callable", "null", "lone \xed\xa0\x80 surrogate"
	// The typed request's encoder refuses the text before the operation is asked, so it goes as JSON text with the unit escaped.
	_, err := core.NativeCall("host.value.require", `{"rule":"`+rule+`","kind":"`+kind+`","name":"`+strings.ReplaceAll(name, "\xed\xa0\x80", `\ud800`)+`"}`)
	out := a_envelope(nil, err)
	return map[string]any{"code": out["code"], "message": fmt.Sprint(out["error"])[:21]}
}

// requiredMemberMissing: a request whose descriptor lacks its required `name` is refused by Rust with Rust's own error.
func requiredMemberMissing() any {
	// The typed descriptor writes a `name` of its own, so this goes as an operation step that wants an error does: as written.
	payload := map[string]any{"descriptors": []any{map[string]any{"description": "d", "schema": map[string]any{}}}}
	data, err := (&IshClient{}).invoke("tool.from_descriptors", payload, true)
	if errors.As(err, new(unholdable)) {
		_, err = rawCall("tool.from_descriptors", payload)
	}
	out := a_envelope(data, err)
	return map[string]any{"code": out["code"], "message": out["error"]}
}

// hostPrimitiveWithoutDescriptor: a host tool with a handler and no descriptor is sent as it is (no name, an executor) and
// Rust refuses the run with its own error before any dispatch: no SDK checks a descriptor itself.
func hostPrimitiveWithoutDescriptor() any {
	handlers := a_handlers{Tools: []ish.Tool{{Function: func(map[string]any, *ish.Cancellation) (any, error) { return "unused", nil }}}}
	handlers.Model = mapModel(func(context.Context, map[string]any) (map[string]any, error) {
		return map[string]any{"content": "done"}, nil
	})
	out := a_envelope(a_runAgent(context.Background(), map[string]any{"user_prompt": "go"}, handlers, false))
	return map[string]any{"code": out["code"], "message": out["error"]}
}

const nestedSchema = `{"type":"object","properties":{"city":{"type":"string","enum":["oslo","rome"]},"options":{"type":"object","properties":{"days":{"type":"integer","minimum":1,"maximum":14},"tags":{"type":"array","items":{"type":"string"}},"units":{"type":"object","properties":{"temp":{"type":"string"}},"required":["temp"]}},"required":["days"]}},"required":["city"],"additionalProperties":false}`

// jsonSchemaMembers: nested JSON-schema members come back from Rust unchanged.
func jsonSchemaMembers() any {
	var schema any
	if err := json.Unmarshal([]byte(nestedSchema), &schema); err != nil {
		panic(err)
	}
	out := a_call("tool.from_descriptors", map[string]any{"descriptors": []any{map[string]any{"name": "t", "description": "d", "schema": schema, "output_schema": schema}}})
	data, _ := out["data"].(map[string]any)
	tools, _ := data["tools"].([]any)
	tool, _ := tools[0].(map[string]any)
	// The descriptor Rust returns carries the full JSON Schema of the parameters as its `schema` member.
	return map[string]any{"parameters": tool["schema"], "output_schema": tool["output_schema"]}
}
