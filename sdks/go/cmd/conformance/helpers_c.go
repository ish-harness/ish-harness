package main

// helpers_c.go holds the host-callback probes and small JSON helpers of the facade-method, facade-surface and
// restored-surface cases (the Go counterparts of the Rust runner's FacadeStepProbe, facade_entry,
// SideEffectProbe/side_effect_entry and EngineProbe/invoke_with_engine).

import (
	"errors"
	"fmt"
	"sync"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// c_json is a value as plain JSON data, decoded the way invoke decodes responses.
func c_json(v any) (any, error) {
	text, err := encodeJSON(v)
	if err != nil {
		return nil, err
	}
	var out any
	if err := decodeJSON(text, &out); err != nil {
		return nil, err
	}
	return out, nil
}

// c_map is a response as a JSON object (an empty map for null).
func c_map(v any, err error) (map[string]any, error) {
	if err != nil {
		return nil, err
	}
	data, err := c_json(v)
	if err != nil {
		return nil, err
	}
	if data == nil {
		return map[string]any{}, nil
	}
	m, ok := data.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("response is not a JSON object (%T)", data)
	}
	return m, nil
}

// c_code is the stable code of a failed call (nil when the call succeeded or the error has no code).
func c_code(err error) any {
	var coded interface{ Code() *string }
	if errors.As(err, &coded) && coded.Code() != nil {
		return *coded.Code()
	}
	return nil
}

// c_handle is the "handle" member of a create response.
func c_handle(response map[string]any) string { return asString(response["handle"]) }

// c_close releases a handle through handle.close.
func c_close(client *IshClient, handle string) error {
	_, err := invoke(client, "handle.close", map[string]any{"handle": handle})
	return err
}

// c_stepProbe is the host step of the facade-method cases: counts its calls and answers output, or fails with
// "boom" when answers is false.
type c_stepProbe struct {
	mu      sync.Mutex
	calls   int
	output  any
	answers bool
}

func (p *c_stepProbe) handler() c_hostFunction {
	return func(_ string, _ any, _ *ish.Cancellation) (any, error) {
		p.mu.Lock()
		defer p.mu.Unlock()
		p.calls++
		if !p.answers {
			return nil, isherrors.NewError("boom", nil, nil, nil)
		}
		return p.output, nil
	}
}

func (p *c_stepProbe) count() int {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.calls
}

// c_hostFunction is a host callback of a harness entry point: it also receives the name Rust called (the probes
// count and answer by name).
type c_hostFunction func(name string, arguments any, cancellation *ish.Cancellation) (any, error)

// c_route is the host function as a route of the internal layer.
func c_route(function c_hostFunction) core.Route {
	if function == nil {
		return nil
	}
	return func(name string, raw []byte, _ uint64, cancellation *core.Cancellation) core.Work {
		return core.DecodeThen(raw, func(input any) core.Work { return core.Done(function(name, input, cancellation)) })
	}
}

// c_facadeEntry runs a host-callback entry point (graph run or callback step) of the workflow with the probe; the
// response data or the error. The store is the persistence handle the case opened, which the public Workflow cannot
// take, so the entry point runs through the internal layer with the request as given.
func c_facadeEntry(client *IshClient, graph bool, request map[string]any, probe *c_stepProbe) (map[string]any, error) {
	if graph {
		return b_runGraphRequest(client, request, probe.handler())
	}
	if _, err := viaJSON[types.WorkflowCallbackStepRunRequest](request); err != nil {
		return nil, isherrors.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
	}
	return c_map(core.RunEntryAs[types.WorkflowCallbackStepRunResponse](nil, "ish_ffi_workflow_callback_step_run_completion", request,
		c_route(probe.handler()), nil, false, 0))
}

// c_sideEffectCall is one (name, input) a side-effect callback received.
type c_sideEffectCall struct {
	name  string
	input any
}

// c_sideEffectProbe is the host callback of the facade_surface_side_effect case: records each (name, input) and
// answers the tool with {"charged":"fresh"} and the reserved status lookup with lookup (nil: a confirmed miss).
type c_sideEffectProbe struct {
	mu     sync.Mutex
	calls  []c_sideEffectCall
	lookup any
}

func (p *c_sideEffectProbe) record(name string, input any) {
	p.mu.Lock()
	defer p.mu.Unlock()
	data, _ := c_json(input)
	p.calls = append(p.calls, c_sideEffectCall{name: name, input: data})
}

// c_sideEffectEntry is TransactionalSideEffect.Execute with the probe; the response data or the error.
func c_sideEffectEntry(client *IshClient, request map[string]any, probe *c_sideEffectProbe) (any, error) {
	request = cloneMap(request)
	registered := request["registered_handlers"]
	delete(request, "registered_handlers")
	hasLookup := false
	switch names := registered.(type) {
	case []string:
		for _, name := range names {
			hasLookup = hasLookup || name == "__ish_status_lookup"
		}
	case []any:
		for _, name := range names {
			hasLookup = hasLookup || name == "__ish_status_lookup"
		}
	}
	routes := map[string]core.Route{}
	if hasLookup {
		routes["__ish_status_lookup"] = c_route(func(name string, input any, _ *ish.Cancellation) (any, error) {
			probe.record(name, input)
			return probe.lookup, nil
		})
	}
	if _, err := viaJSON[types.TransactionalSideEffectRunRequest](request); err != nil {
		return nil, isherrors.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
	}
	names := []string{asString(request["tool_name"])}
	if hasLookup {
		names = append(names, "__ish_status_lookup")
	}
	request["registered_handlers"] = names
	// The store is the persistence handle the case opened (the public SideEffect takes a Persistence it holds), so
	// the entry point runs through the internal layer.
	out, err := core.RunEntryAs[any](nil, "ish_ffi_transactional_side_effect_run_completion", request,
		c_route(func(name string, input any, _ *ish.Cancellation) (any, error) {
			probe.record(name, input)
			return map[string]any{"charged": "fresh"}, nil
		}), routes, false, 0)
	if err != nil {
		return nil, err
	}
	return c_json(out)
}

// c_engineProbe is a host policy engine of the data_policy_engine case: records each request and answers with answer.
type c_engineProbe struct {
	mu     sync.Mutex
	seen   []any
	answer func(args map[string]any) any
}

func (p *c_engineProbe) handler() c_hostFunction {
	return func(_ string, arguments any, _ *ish.Cancellation) (any, error) {
		data, err := c_json(arguments)
		if err != nil {
			return nil, err
		}
		out := p.answer(asMap(data))
		p.mu.Lock()
		p.seen = append(p.seen, data)
		p.mu.Unlock()
		return out, nil
	}
}

// c_first is the first request the engine received (nil when none).
func (p *c_engineProbe) c_first() any {
	p.mu.Lock()
	defer p.mu.Unlock()
	if len(p.seen) == 0 {
		return nil
	}
	return p.seen[0]
}

// c_invokeWithEngine runs a host-handler operation of the policy (check, sanitize, unmask) on the policy handle the
// case created; engine (when given) serves the host policy engine (the handler 'policy_engine'). The public DataPolicy
// owns the handle it creates, so the operation runs through the internal layer with the payload as given.
func c_invokeWithEngine(op string, payload map[string]any, engine *c_engineProbe) (map[string]any, error) {
	routes := map[string]core.Route{}
	names := []string{}
	if engine != nil {
		routes["policy_engine"] = c_route(engine.handler())
		names = append(names, "policy_engine")
	}
	invalid := func(err error) error { return isherrors.NewError(err.Error(), codeOf("invalid_argument"), nil, nil) }
	switch op {
	case "data_policy.engine.check":
		if _, err := viaJSON[types.DataPolicyEngineCheckRequest](payload); err != nil {
			return nil, invalid(err)
		}
		return c_map(core.CallHandlers[types.DataPolicyEngineCheckResponse](nil, op, "registered_handlers", payload, routes, names, false))
	case "data_policy.engine.sanitize":
		if _, err := viaJSON[types.DataPolicyEngineSanitizeRequest](payload); err != nil {
			return nil, invalid(err)
		}
		return c_map(core.CallHandlers[types.DataPolicyEngineSanitizeResponse](nil, op, "registered_handlers", payload, routes, names, false))
	case "data_policy.engine.unmask":
		if _, err := viaJSON[types.DataPolicyEngineUnmaskRequest](payload); err != nil {
			return nil, invalid(err)
		}
		return c_map(core.CallHandlers[types.DataPolicyEngineUnmaskResponse](nil, op, "registered_handlers", payload, routes, names, false))
	}
	return nil, isherrors.NewError("not a policy engine operation: "+op, nil, nil, nil)
}

// c_field is a member path of a JSON value (nil when absent).
func c_field(v any, keys ...string) any {
	for _, key := range keys {
		v = asMap(v)[key]
	}
	return v
}

// c_pluck is one member of each object of a JSON array.
func c_pluck(rows any, key string) []any {
	out := []any{}
	for _, row := range asSlice(rows) {
		out = append(out, asMap(row)[key])
	}
	return out
}

// c_invokeAny runs one operation through the typed client method the SDK generated for it, like invoke, and returns
// its response as any JSON value (an operation such as context.compact_messages answers with an array).
func c_invokeAny(client *IshClient, op string, payload map[string]any) (any, error) {
	if _, ok := typedCalls[op]; !ok {
		return nil, isherrors.NewError("the SDK has no client method for operation "+op, codeOf("invalid_argument"), nil, nil)
	}
	if _, err := encodeJSON(payload); err != nil {
		return nil, isherrors.NewError(err.Error(), codeOf("invalid_argument"), nil, nil)
	}
	response, err := rawCall(op, payload)
	if err != nil {
		return nil, err
	}
	return c_json(response)
}
