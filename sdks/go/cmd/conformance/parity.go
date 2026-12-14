package main

// parity.go: the Go runner's probes of the forms every SDK has (stream and policy call forms on the Agent and the
// client, and sync and asynchronous handlers of every kind in blocking and asynchronous calls), through the generated SDK's public API only.

import (
	"context"
	"errors"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// later is a future still pending when it is returned, resolved with value after a short delay.
func later[T any](value T) *ish.Future[T] {
	return ish.Go(func() (T, error) {
		time.Sleep(20 * time.Millisecond)
		return value, nil
	})
}

// echoSetup is the setup of the agent_call_forms probe: host tool echo and a model that calls it with {"value":"x"},
// then answers "done".
func echoSetup() (ish.AgentRequest, *script) {
	s := newScript(toolCall("echo", map[string]any{"value": "x"}), map[string]any{"content": "done"})
	prompt := "go"
	return ish.AgentRequest{UserPrompt: &prompt,
		Tools: []ish.Tool{s.tool("echo", "Echo a value")}, ModelProvider: mapModel(s.model)}, s
}

// caller runs one call form on the Agent (the setup registered on the agent, the run's request only the prompt) or on
// the client (the whole setup in the request).
type caller struct {
	agent  *ish.Agent
	client *ish.Client
	r      ish.AgentRequest
}

func newCaller(c *ish.Client, object string, r ish.AgentRequest) caller {
	if object == "client" {
		return caller{client: c, r: r}
	}
	base := r
	base.Tools = nil
	agent := ish.NewAgent(c, base)
	agent.AddTools(r.Tools)
	return caller{agent: agent, r: r}
}

// agentStreamForms: the eight stream forms on the Agent and on the client; event types of the event forms and the
// `event:` names of the SSE frames.
func agentStreamForms(c *ish.Client) any {
	forms := []string{"stream", "stream_async", "stream_to", "stream_to_async", "stream_sse", "stream_sse_async",
		"stream_sse_to", "stream_sse_to_async"}
	ctx := context.Background()
	var events, sseEvents, contents []any
	equal := true
	for _, object := range []string{"agent", "client"} {
		for _, form := range forms {
			r, _ := echoSetup()
			k := newCaller(c, object, r)
			var mu sync.Mutex
			got := []any{}
			add := func(v any) {
				mu.Lock()
				got = append(got, v)
				mu.Unlock()
			}
			onEvent := func(e ish.StreamEvent) error { add(e.EventType); return nil }
			onFrame := func(f string) error { add(frameEvent(f)); return nil }
			var out *ish.AgentRunResponse
			var err error
			switch {
			case form == "stream" && k.agent != nil:
				s := k.agent.Stream(ctx, "go")
				for e := range s.All() {
					onEvent(e)
				}
				out, err = s.Result()
			case form == "stream":
				s := k.client.Stream(ctx, k.r)
				for e := range s.All() {
					onEvent(e)
				}
				out, err = s.Result()
			case form == "stream_async" && k.agent != nil:
				s := k.agent.StreamAsync(ctx, "go")
				for e := range s.Items() {
					onEvent(e)
				}
				out, err = s.Result().Wait()
			case form == "stream_async":
				s := k.client.StreamAsync(ctx, k.r)
				for e := range s.Items() {
					onEvent(e)
				}
				out, err = s.Result().Wait()
			case form == "stream_to" && k.agent != nil:
				out, err = k.agent.StreamTo(ctx, "go", ish.EventFunc(onEvent))
			case form == "stream_to":
				out, err = k.client.StreamTo(ctx, k.r, ish.EventFunc(onEvent))
			case form == "stream_to_async" && k.agent != nil:
				out, err = k.agent.StreamToAsync(ctx, "go", ish.EventFunc(onEvent)).Wait()
			case form == "stream_to_async":
				out, err = k.client.StreamToAsync(ctx, k.r, ish.EventFunc(onEvent)).Wait()
			case form == "stream_sse" && k.agent != nil:
				s := k.agent.StreamSse(ctx, "go")
				for f := range s.All() {
					onFrame(f)
				}
				out, err = s.Result()
			case form == "stream_sse":
				s := k.client.StreamSse(ctx, k.r)
				for f := range s.All() {
					onFrame(f)
				}
				out, err = s.Result()
			case form == "stream_sse_async" && k.agent != nil:
				s := k.agent.StreamSseAsync(ctx, "go")
				for f := range s.Items() {
					onFrame(f)
				}
				out, err = s.Result().Wait()
			case form == "stream_sse_async":
				s := k.client.StreamSseAsync(ctx, k.r)
				for f := range s.Items() {
					onFrame(f)
				}
				out, err = s.Result().Wait()
			case form == "stream_sse_to" && k.agent != nil:
				out, err = k.agent.StreamSseTo(ctx, "go", ish.FrameFunc(onFrame))
			case form == "stream_sse_to":
				out, err = k.client.StreamSseTo(ctx, k.r, ish.FrameFunc(onFrame))
			case form == "stream_sse_to_async" && k.agent != nil:
				out, err = k.agent.StreamSseToAsync(ctx, "go", ish.FrameFunc(onFrame)).Wait()
			case form == "stream_sse_to_async":
				out, err = k.client.StreamSseToAsync(ctx, k.r, ish.FrameFunc(onFrame)).Wait()
			}
			if err != nil {
				// A failed form is the case's failure, not an outcome every form could share.
				return map[string]any{"error": object + " " + form + ": " + err.Error()}
			}
			if events == nil {
				events = got
			}
			if strings.HasPrefix(form, "stream_sse") && sseEvents == nil {
				sseEvents = got
			}
			equal = equal && jsonEqual(events, got)
			contents = append(contents, content(out))
		}
	}
	for _, c := range contents {
		equal = equal && c == contents[0]
	}
	return map[string]any{"objects": []any{"agent", "client"}, "forms": anys(forms), "content": contents[0],
		"event_types": distinct(events), "sse_event_types": distinct(sseEvents), "all_forms_equal": equal}
}

// distinct is the event names in first-seen order, each once.
func distinct(names []any) []any {
	seen, out := map[any]bool{}, []any{}
	for _, n := range names {
		if !seen[n] {
			seen[n] = true
			out = append(out, n)
		}
	}
	return out
}

func anys(xs []string) []any {
	out := []any{}
	for _, x := range xs {
		out = append(out, x)
	}
	return out
}

// agentPolicyForms: the four policy forms on the Agent and the client; blocking forms with a synchronous policy,
// asynchronous forms with a synchronous and an asynchronous one. The policy allows everything and counts its calls.
func agentPolicyForms(c *ish.Client) any {
	forms := []string{"run_with_policy", "run_with_policy_async", "stream_with_policy", "stream_with_policy_async"}
	ctx := context.Background()
	type outcome struct {
		Content  any
		Requests int64
		Events   []any
	}
	var first *outcome
	equal := true
	for _, object := range []string{"agent", "client"} {
		for _, form := range forms {
			kinds := []string{"sync"}
			if strings.HasSuffix(form, "_async") {
				kinds = append(kinds, "async")
			}
			for _, kind := range kinds {
				r, _ := echoSetup()
				r.SanitizeLiteralArguments = ref(true) // Rust consults the policy on the tool call's arguments
				k := newCaller(c, object, r)
				var calls atomic.Int64
				policy := ish.PolicyDecisionFunc(func(map[string]any) (any, error) {
					calls.Add(1)
					if kind == "async" {
						return later(true), nil
					}
					return true, nil
				})
				var mu sync.Mutex
				events := []any{}
				onEvent := func(e ish.StreamEvent) error {
					mu.Lock()
					events = append(events, e.EventType)
					mu.Unlock()
					return nil
				}
				var out *ish.AgentRunResponse
				var err error
				switch {
				case form == "run_with_policy" && k.agent != nil:
					out, err = k.agent.RunWithPolicy(ctx, "go", policy)
				case form == "run_with_policy":
					out, err = k.client.RunWithPolicy(ctx, k.r, policy)
				case form == "run_with_policy_async" && k.agent != nil:
					out, err = k.agent.RunWithPolicyAsync(ctx, "go", policy).Wait()
				case form == "run_with_policy_async":
					out, err = k.client.RunWithPolicyAsync(ctx, k.r, policy).Wait()
				case form == "stream_with_policy" && k.agent != nil:
					out, err = k.agent.StreamWithPolicy(ctx, "go", ish.EventFunc(onEvent), policy)
				case form == "stream_with_policy":
					out, err = k.client.StreamWithPolicy(ctx, k.r, ish.EventFunc(onEvent), policy)
				case form == "stream_with_policy_async" && k.agent != nil:
					out, err = k.agent.StreamWithPolicyAsync(ctx, "go", ish.EventFunc(onEvent), policy).Wait()
				case form == "stream_with_policy_async":
					out, err = k.client.StreamWithPolicyAsync(ctx, k.r, ish.EventFunc(onEvent), policy).Wait()
				}
				if err != nil {
					// A failed form is the case's failure, not an outcome every form could share.
					return map[string]any{"error": object + " " + form + " " + kind + ": " + err.Error()}
				}
				got := &outcome{Content: content(out), Requests: calls.Load()}
				if strings.HasPrefix(form, "stream") {
					got.Events = events
				}
				if first == nil {
					first = got
				}
				equal = equal && got.Content == first.Content && got.Requests == first.Requests
			}
		}
	}
	return map[string]any{"objects": []any{"agent", "client"}, "forms": anys(forms), "content": first.Content,
		"policy_requests": first.Requests, "all_forms_equal": equal, "lambda_kinds": []any{"sync", "async"}}
}

// handlerSetup is a run whose handler of kind is synchronous or asynchronous (a future still pending when returned).
func handlerSetup(kind string, async bool) ish.AgentRequest {
	prompt := "go"
	r := ish.AgentRequest{UserPrompt: &prompt}
	executor := func(result any) ish.ToolHandler {
		if async {
			return ish.AsyncToolFunc(func(context.Context, map[string]any) *ish.Future[any] { return later(result) })
		}
		return ish.ToolFunc(func(context.Context, map[string]any) (any, error) { return result, nil })
	}
	called := ""
	arguments := map[string]any{"value": "x"}
	parameters := map[string]any{"type": "object", "properties": map[string]any{"value": map[string]any{"type": "string"}}}
	switch kind {
	case "tool", "policy":
		called = "echo"
		r.AddTool(ish.Tool{Name: "echo", Parameters: parameters, Execute: executor("echo:ok")})
	case "workflow":
		called = "publish"
		r.AddWorkflow(ish.Tool{Name: "publish", Parameters: parameters, Execute: executor("publish:ok")})
	case "subagent":
		called, arguments = "task", map[string]any{"subagent_name": "helper", "prompt": "x"}
		var execute ish.HostSubagentHandler = ish.HostSubagentFunc(func(context.Context, string, *string) (any, error) { return "helper:ok", nil })
		if async {
			execute = ish.AsyncHostSubagentFunc(func(context.Context, string, *string) *ish.Future[any] { return later[any]("helper:ok") })
		}
		helper, err := ish.NewHostSubagent("helper", "Helps", execute, nil)
		if err != nil {
			panic(err)
		}
		r.AddSubagent(helper)
	}
	turn := 0
	var mu sync.Mutex
	reply := func() map[string]any {
		mu.Lock()
		defer mu.Unlock()
		turn++
		if turn == 1 && called != "" {
			return toolCall(called, arguments)
		}
		return map[string]any{"content": "done"}
	}
	switch {
	case kind == "model" && async:
		r.ModelProvider = mapModelAsync(func(context.Context, map[string]any) *ish.Future[map[string]any] { return later(reply()) })
	default:
		r.ModelProvider = mapModel(func(context.Context, map[string]any) (map[string]any, error) { return reply(), nil })
	}
	switch {
	case kind == "lifecycle" && async:
		r.LifecycleAsync = func(context.Context, map[string]any) *ish.Future[any] { return later[any](nil) }
	case kind == "lifecycle":
		r.Lifecycle = func(context.Context, map[string]any) (any, bool, error) { return nil, false, nil }
	case kind == "policy" && async:
		r.SanitizeLiteralArguments = ref(true)
		r.PolicyEngine = ish.AsyncPolicyDecisionFunc(func(map[string]any) *ish.Future[any] { return later[any](true) })
	case kind == "policy":
		r.SanitizeLiteralArguments = ref(true)
		r.PolicyEngine = ish.PolicyDecisionFunc(func(map[string]any) (any, error) { return true, nil })
	case kind == "persistence" && async:
		r.HostPersistence = ish.HostPersistence{EndTraceAsync: func(context.Context, ish.HostPersistenceRequest) *ish.Future[any] { return later[any](nil) }}
	case kind == "persistence":
		r.HostPersistence = ish.HostPersistence{EndTrace: func(context.Context, ish.HostPersistenceRequest) error { return nil }}
	}
	return r
}

// hostHandlerForms: a synchronous and an asynchronous handler of every kind in a blocking run (Agent.Run) and an
// asynchronous one (Agent.RunAsync): the run's content, or the code of its error.
func hostHandlerForms(c *ish.Client) any {
	kinds := []string{"tool", "workflow", "subagent", "model", "lifecycle", "policy", "persistence"}
	outcome := func(out *ish.AgentRunResponse, err error) any {
		if code := errorCode(err); code != nil {
			return code
		}
		if err != nil {
			return err.Error()
		}
		return content(out)
	}
	ctx := context.Background()
	result := map[string]any{"kinds": anys(kinds)}
	for _, kind := range kinds {
		agent := ish.NewAgent(c, ish.AgentRequest{})
		result[kind] = map[string]any{
			"sync_in_blocking":  outcome(agent.Run(ctx, defaults(c, agent, handlerSetup(kind, false)))),
			"sync_in_async":     outcome(agent.RunAsync(ctx, defaults(c, agent, handlerSetup(kind, false))).Wait()),
			"async_in_async":    outcome(agent.RunAsync(ctx, defaults(c, agent, handlerSetup(kind, true))).Wait()),
			"async_in_blocking": outcome(agent.Run(ctx, defaults(c, agent, handlerSetup(kind, true)))),
		}
	}
	return result
}

// defaults makes a an agent of c over r and returns r's user prompt, the prompt of the agent call.
func defaults(c *ish.Client, a *ish.Agent, r ish.AgentRequest) string {
	*a = *ish.NewAgent(c, r)
	if r.UserPrompt == nil {
		return ""
	}
	return *r.UserPrompt
}

// callableRequirements: a nil handler or generate function is reported to Rust, whose error is returned.
func callableRequirements(c *ish.Client) any {
	refused := func(err error) any {
		var ishErr *ish.Error
		if !errors.As(err, &ishErr) {
			return map[string]any{"code": nil, "message": rustMessage(err)}
		}
		return map[string]any{"code": ishErr.Code, "message": ishErr.Error()}
	}
	_, handlerErr := ish.NewHostHandlers(map[string]ish.HostHandler{"x": nil})
	generateErr := func() (err error) {
		defer func() {
			if recovered := recover(); recovered != nil {
				err, _ = recovered.(error)
			}
		}()
		ish.NewHostModelProvider(nil, nil)
		return nil
	}()
	return map[string]any{"handler": refused(handlerErr), "generate": refused(generateErr)}
}

// hostArgumentChecks: a value the host cannot hand Rust (a wrong sandbox, a host provider given as a model, an option no
// primitive takes) is reported to Rust, whose error is returned.
func hostArgumentChecks(c *ish.Client) any {
	refused := func(err error) any {
		var ishErr *ish.Error
		if !errors.As(err, &ishErr) {
			return map[string]any{"code": nil, "message": rustMessage(err)}
		}
		return map[string]any{"code": ishErr.Code, "message": ishErr.Error()}
	}
	_, sandboxErr := ish.FilesystemTools(42, nil)
	_, modelErr := c.ModelArgumentCheck(ish.ModelArgumentCheckRequest{Field: ref(ish.ModelArgumentCheckRequestFieldModel), HostProvider: ref(true), Config: ref(false)})
	_, optionsErr := c.HostOptionsValidate(ish.HostOptionsValidateRequest{Kind: ref(ish.HostOptionsValidateRequestKindHostSubagent), Options: []string{"bogus"}})
	return map[string]any{"sandbox_or_path": refused(sandboxErr), "model_argument": refused(modelErr), "options": refused(optionsErr)}
}
