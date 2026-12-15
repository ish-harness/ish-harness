package main

// parity.go: the Go runner's probes of the forms every SDK has (stream and policy call forms on the Agent and the
// client, and sync and asynchronous handlers of every kind in blocking and asynchronous calls) and of the host values
// Rust refuses, through the generated SDK's public API only, as the Rust runner's probes compute them
// (sdks/conformance/rust/src/leftovers.rs).

import (
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// streamForms are the stream forms (blocking pull, async pull, blocking callback, async callback; events and SSE
// frames).
var streamForms = []string{"stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async",
	"stream_sse_to", "stream_sse_to_async"}

// agentStreamForms: every stream form on the Agent and on the client: one Rust pull stream.
func agentStreamForms(c ish.IshClient) any {
	events := callForm(c, "stream")
	frames := callForm(c, "stream_sse")
	content := callForm(c, "run")
	equal := true
	for _, form := range streamForms {
		want := events
		if strings.HasPrefix(form, "stream_sse") {
			want = frames
		}
		equal = equal && jsonEqual(callForm(c, form), want)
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
func agentPolicyForms(c ish.IshClient) any {
	request := map[string]any{"user_prompt": "go", "tools": []any{a_tool("echo", "Echo a value")},
		"sanitize_literal_arguments": true}
	s := echoScript(allow)
	content := a_get(s.run(c, request), "data", "content")
	policyRequests := s.policyCount()
	streamed := echoScript(allow)
	result, _ := streamed.stream(c, request)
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
func hostHandlerForms(c ish.IshClient) any {
	kinds := []string{"tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"}
	completed := a_get(asyncToolRun(c, false), "data", "content")
	rejected := asyncToolRun(c, true)["code"]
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
func callableRequirements(c ish.IshClient) any {
	refused := func(role string) any {
		out := a_call(c, "host.value.require", map[string]any{"rule": "callable", "name": role, "kind": "null"})
		return map[string]any{"code": out["code"], "message": out["error"]}
	}
	return map[string]any{"handler": refused("handler"), "generate": refused("generate")}
}

// hostArgumentChecks: what Rust answers when the host reports a value it cannot hand over (a wrong sandbox, a host
// provider given as a model, an option no primitive takes); every SDK reports the same facts and raises these errors.
func hostArgumentChecks(c ish.IshClient) any {
	refused := func(op string, payload map[string]any) any {
		out := a_call(c, op, payload)
		return map[string]any{"code": out["code"], "message": out["error"]}
	}
	return map[string]any{
		"sandbox_or_path": refused("host.value.require",
			map[string]any{"rule": "sandbox_or_path", "kind": "number", "matches": false}),
		"model_argument": refused("model.argument.check",
			map[string]any{"field": "model", "host_provider": true, "config": false}),
		"options": refused("host.options.validate",
			map[string]any{"kind": "host_subagent", "options": []any{"bogus"}}),
	}
}
