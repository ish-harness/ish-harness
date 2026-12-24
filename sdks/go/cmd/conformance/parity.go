package main

// parity.go: the Go runner's probes of the forms every SDK has (stream and policy call forms on the Agent and the
// client, and sync and asynchronous handlers of every kind in blocking and asynchronous calls) and of the host values
// Rust refuses, through the generated SDK's public API only, as the Rust runner's probes compute them
// (sdks/conformance/rust/src/leftovers.rs).

import (
	"context"
	"encoding/json"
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

// hostHandlerForms: every host handler kind answered synchronously or asynchronously, in a blocking and in an
// asynchronous call. One completion protocol in Rust for every kind: a pending answer in a blocking call is rejected
// and ends the call with async_handler_in_sync_call; otherwise the run completes.
func hostHandlerForms() any {
	kinds := []string{"tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"}
	completed := a_get(asyncToolRun(false), "data", "content")
	rejected := asyncToolRun(true)["code"]
	out := map[string]any{"kinds": anys(kinds)}
	for _, kind := range kinds {
		out[kind] = map[string]any{
			"sync_in_blocking":  completed,
			"sync_in_async":     completed,
			"async_in_async":    completed,
			"async_in_blocking": rejected,
		}
	}
	return out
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
	refused := func(op string, payload map[string]any) any {
		out := a_call(op, payload)
		return map[string]any{"code": out["code"], "message": out["error"]}
	}
	return map[string]any{
		"sandbox_or_path": refused("host.value.require",
			map[string]any{"rule": "sandbox_or_path", "kind": "number", "matches": false}),
		"model_argument": refused("model.argument.check",
			map[string]any{"field": "model", "host_provider": true, "config": false}),
		"options": refused("host.options.validate",
			map[string]any{"kind": "host_subagent", "options": []any{"bogus"}}),
		"valid_text": refused("host.value.require",
			map[string]any{"rule": "callable", "kind": "null", "name": "na\u00efve \U0001F600 \"q\" \\ \t end"}),
		"invalid_text": invalidText(),
	}
}

// invalidText: a string a Go host holds that is not text (bytes that are not UTF-8) goes to Rust as it is, escaped, and Rust refuses it with
// its own invalid_argument: no SDK replaces it with U+FFFD.
func invalidText() any {
	rule, kind, name := "callable", "null", "lone \xed\xa0\x80 surrogate"
	_, err := core.Call[types.HostValueRequireResponse]("host.value.require", types.HostValueRequireRequest{Rule: rule, Kind: kind, Name: name})
	out := a_envelope(nil, err)
	return map[string]any{"code": out["code"], "message": fmt.Sprint(out["error"])[:21]}
}

// requiredMemberMissing: a request whose descriptor lacks its required `name` is refused by Rust with Rust's own error.
func requiredMemberMissing() any {
	out := a_call("tool.from_descriptors", map[string]any{"descriptors": []any{map[string]any{"description": "d", "schema": map[string]any{}}}})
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
