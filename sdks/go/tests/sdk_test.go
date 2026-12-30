// Behaviour of the generated Go SDK against the in-process core (the Go form of crates/ish-harness/tests/sdk.rs).
package tests

import (
	"errors"
	"fmt"
	"math"
	"strings"
	"sync/atomic"
	"testing"
	"time"
	"weak"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/internal/native"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

const abcSha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"

func TestNestedRequestReportsEncodingFailure(t *testing.T) {
	if _, err := core.Nested("options", func() {}); err == nil {
		t.Fatal("an unencodable nested request was accepted")
	}
}

func TestUnencodableAgentRequestNeverCallsTheModel(t *testing.T) {
	load(t)
	calls := 0
	agent := ish.Agent{ModelHandler: func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		calls++
		return types.ModelResponse{}, nil
	}}
	_, err := agent.RunWith("hello", types.AgentRunRequest{ModelConfig: func() {}})
	if err == nil {
		t.Fatal("an unencodable request was accepted")
	}
	if calls != 0 {
		t.Fatal("the model was called")
	}
}

// load loads the native library the way the first call of a program does (ISH_NATIVE_LIBRARY, else the bundled copy).
func load(t *testing.T) {
	t.Helper()
	if err := core.LoadNative(); err != nil {
		t.Fatal(err)
	}
}

func sha(text string) types.CryptoSha256Request { return types.CryptoSha256Request{Text: text} }

func codeOf(t *testing.T, err error) string {
	t.Helper()
	var typed interface{ Code() *string }
	if !errors.As(err, &typed) {
		t.Fatalf("not an ISH error: %v", err)
	}
	if typed.Code() == nil {
		t.Fatalf("the error has no code: %v", err)
	}
	return *typed.Code()
}

func TestOperationReturnsItsTypedResponse(t *testing.T) {
	response, err := core.Call[types.CryptoSha256Response]("crypto.sha256", sha("abc"))
	if err != nil {
		t.Fatal(err)
	}
	if response.Sha256 != abcSha256 {
		t.Fatalf("sha256 = %s", response.Sha256)
	}
}

// There is no client in 0.2.0: the closest preserved property is that a closed class answers Rust's closed-handle error, typed.
func TestClosedClientFailsWithRustsError(t *testing.T) {
	bus, err := ish.NewEventBus(ish.EventBusOptions{})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := bus.Subscribe("*"); err != nil {
		t.Fatal(err)
	}
	for range 2 {
		if err := bus.Close(); err != nil {
			t.Fatal(err)
		}
	}
	_, err = bus.Publish("orders.created", map[string]any{})
	if code := codeOf(t, err); code != "handle_closed" {
		t.Fatalf("code = %s", code)
	}
	if !strings.Contains(err.Error(), "closed") {
		t.Fatalf("message = %q", err.Error())
	}
	if _, ok := errors.AsType[*isherrors.HandleClosedError](err); !ok {
		t.Fatalf("not a HandleClosedError: %T", err)
	}
}

func TestRustRefusesANonFiniteNumber(t *testing.T) {
	nan := 0.0
	nan /= nan
	_, err := ish.Agent{Timeout: &nan, ModelHandler: answer("done")}.Run("x")
	if code := codeOf(t, err); code != "invalid_argument" || !strings.Contains(err.Error(), "non-finite") {
		t.Fatalf("code = %s (%v)", code, err)
	}
}

func TestFacadeOwnsItsHandleAndCloseIsIdempotent(t *testing.T) {
	scratch, err := ish.NewScratchpad(ish.ScratchpadOptions{})
	if err != nil {
		t.Fatal(err)
	}
	if id, err := core.HandleOf(scratch); err != nil || id == "" {
		t.Fatalf("handle %q %v", id, err)
	}
	for range 2 {
		if err := scratch.Close(); err != nil {
			t.Fatal(err)
		}
	}
	_, err = core.HandleOf(scratch)
	if code := codeOf(t, err); code != "handle_closed" {
		t.Fatalf("code = %s", code)
	}
}

// 2^53 + 1 has no exact double: it goes to Rust in a request and comes back in its answer as the same integer.
func TestAnIntegerAbove2To53RoundTripsExactly(t *testing.T) {
	load(t)
	context, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer context.Close()
	if _, err := context.Set("n", int64(9007199254740993)); err != nil {
		t.Fatal(err)
	}
	entry, err := context.Get("n")
	if err != nil || entry == nil {
		t.Fatalf("get: %v %v", entry, err)
	}
	if text := fmt.Sprint(entry.Value); text != "9007199254740993" {
		t.Fatalf("the integer came back as %s (%T)", text, entry.Value)
	}
}

// A release of a closed handle (the finalizer of an object closed before) answers closed=false, every time, and touches no other handle; the
// closed object stays closed.
func TestReleasingAHandleAfterItsCloseIsHarmless(t *testing.T) {
	load(t)
	first, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	handle, err := core.HandleOf(first)
	if err != nil {
		t.Fatal(err)
	}
	if err := first.Close(); err != nil {
		t.Fatal(err)
	}
	second, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer second.Close()
	if _, err := second.Set("k", 1); err != nil {
		t.Fatal(err)
	}
	release := func() {
		t.Helper()
		answer, err := core.Call[types.HandleReleaseResponse]("handle.release", map[string]any{"handle": handle})
		if err != nil || answer.Closed {
			t.Fatalf("a release of the closed handle answered %+v %v", answer, err)
		}
	}
	release()
	release()
	if _, err := first.Get("k"); codeOf(t, err) != "handle_closed" {
		t.Fatalf("the closed context answered: %v", err)
	}
	gone := weak.Make(first)
	first = nil
	requireCollected(t, "the closed context", gone)
	if entry, err := second.Get("k"); err != nil || entry == nil || fmt.Sprint(entry.Value) != "1" {
		t.Fatalf("the other context: %+v %v", entry, err)
	}
	release()
}

func TestAsyncFormMatchesBlockingForm(t *testing.T) {
	blocking, err := core.Call[types.CryptoSha256Response]("crypto.sha256", sha("abc"))
	if err != nil {
		t.Fatal(err)
	}
	asynchronous, err := core.Spawn(func() (types.CryptoSha256Response, error) {
		return core.CallCancellable[types.CryptoSha256Response](nil, "crypto.sha256", sha("abc"), true)
	}).Wait()
	if err != nil {
		t.Fatal(err)
	}
	if blocking.Sha256 != asynchronous.Sha256 {
		t.Fatalf("%v != %v", blocking, asynchronous)
	}
	// The same through a public class: the blocking and the async form of one method answer alike.
	allowed, err := ish.Security.CheckDomain("https://example.com/a", []string{"example.com"})
	if err != nil {
		t.Fatal(err)
	}
	allowedAsync, err := ish.Security.CheckDomainAsync("https://example.com/a", []string{"example.com"}).Wait()
	if err != nil || allowed != allowedAsync || !allowed {
		t.Fatalf("blocking %v async %v (%v)", allowed, allowedAsync, err)
	}
}

// answer is a host model that always answers the text.
func answer(text string) func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
	return func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{Content: &text}, nil
	}
}

// hostModel calls the tool echo once, then (once a tool message is in the conversation) answers "done".
func hostModel(calls *atomic.Int64) func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
	return func(request types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
		n := calls.Add(1) - 1
		for _, message := range request.Messages {
			if message.Role == "tool" {
				n = 1
			}
		}
		if n == 0 {
			return types.ModelResponse{ToolCalls: &[]types.ToolCall{{ID: "call_1", Name: "echo", Arguments: map[string]any{"text": "hi"}}}}, nil
		}
		return types.ModelResponse{Content: new("done")}, nil
	}
}

func echoTool(f func(arguments map[string]any) (any, error)) ish.Tool {
	return ish.Tool{Name: "echo", Description: "Echo", Parameters: "text: string",
		Function: func(arguments map[string]any, _ *ish.Cancellation) (any, error) { return f(arguments) }}
}

func TestAgentRunServesHostToolsAndAHostModel(t *testing.T) {
	var calls, seen atomic.Int64
	agent := ish.Agent{
		Tools: []ish.Tool{echoTool(func(arguments map[string]any) (any, error) {
			if arguments["text"] != "hi" {
				t.Errorf("tool arguments %v", arguments)
			}
			seen.Add(1)
			return "echoed", nil
		})},
		ModelHandler: hostModel(&calls),
	}
	response, err := agent.Run("say hi")
	if err != nil {
		t.Fatal(err)
	}
	if response.Content != "done" || response.ToolCallsCount != 1 || seen.Load() != 1 {
		t.Fatalf("content %q tools %d seen %d", response.Content, response.ToolCallsCount, seen.Load())
	}
}

func TestFailingHostToolReportsItsOwnMessage(t *testing.T) {
	var calls atomic.Int64
	agent := ish.Agent{
		Tools:        []ish.Tool{echoTool(func(map[string]any) (any, error) { return nil, errors.New("boom") })},
		ModelHandler: hostModel(&calls),
		ToolErrors:   new(types.ToolErrorPolicyRaise),
	}
	_, err := agent.Run("x")
	if code := codeOf(t, err); code != "host_callback_failed" {
		t.Fatalf("code = %s (%v)", code, err)
	}
	if !strings.Contains(err.Error(), "boom") {
		t.Fatalf("message = %q", err.Error())
	}
}

func TestAgentStreamIteratesEventsAndReturnsTheResult(t *testing.T) {
	stream, err := ish.Agent{ModelHandler: answer("done")}.Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	events := 0
	for _, err := range stream.Events() {
		if err != nil {
			t.Fatal(err)
		}
		events++
	}
	if events == 0 {
		t.Fatal("no events")
	}
	for range 2 {
		if after, err := stream.Next(); after != nil || err != nil {
			t.Fatalf("after the end %v %v", after, err)
		}
	}
	result, err := stream.Result()
	if err != nil || result.Content != "done" {
		t.Fatalf("result %v %v", result, err)
	}
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestCancellationFiresItsCallbacksOnceAndUnsubscribes(t *testing.T) {
	cancellation := must(ish.NewCancellation())
	var fired, removed atomic.Int64
	cancellation.OnCancel(func() { fired.Add(1) })
	unsubscribe, err := cancellation.OnCancel(func() { removed.Add(1) })
	if err != nil || unsubscribe() != nil {
		t.Fatalf("subscribe and unsubscribe: %v", err)
	}
	if cancellation.IsCancelled() {
		t.Fatal("cancelled before Cancel")
	}
	cancellation.Cancel()
	cancellation.Cancel()
	cancellation.OnCancel(func() { fired.Add(1) })
	if !cancellation.IsCancelled() || fired.Load() != 2 || removed.Load() != 0 {
		t.Fatalf("cancelled %v fired %d removed %d", cancellation.IsCancelled(), fired.Load(), removed.Load())
	}
	if cancelled, err := cancellation.Wait(nil); err != nil || !cancelled {
		t.Fatalf("Wait did not report the cancellation: %v %v", cancelled, err)
	}
	negative := -1.0
	if _, err := cancellation.Wait(&negative); err == nil {
		t.Fatal("Rust refuses a negative timeout")
	}
}

func TestACancelledPollEndsWithStreamCancelled(t *testing.T) {
	bus, err := ish.NewEventBus(ish.EventBusOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer bus.Close()
	cancellation := must(ish.NewCancellation())
	cancellation.Cancel()
	subscription, err := bus.Subscribe("*")
	if err != nil || subscription == "" {
		t.Fatalf("subscribe = %v, %v", subscription, err)
	}
	_, err = bus.PollWith(subscription, types.EventsPollRequest{Cancellation: cancellation})
	if code := codeOf(t, err); code != "stream_cancelled" {
		t.Fatalf("code = %s (%v)", code, err)
	}
}

// There is no client in 0.2.0: a zero-value class holds no handle (Close does nothing) and a closed one answers Rust's closed-handle error;
// the nil and zero-value Cancellation parts are unchanged.
func TestZeroValueClientAndCancellationDoNotPanic(t *testing.T) {
	load(t)
	var zeroClass ish.Scratchpad
	if err := zeroClass.Close(); err != nil {
		t.Fatalf("zero class Close: %v", err)
	}
	if err := zeroClass.Close(); err != nil {
		t.Fatalf("zero class second Close: %v", err)
	}
	closed, err := ish.NewScratchpad(ish.ScratchpadOptions{})
	if err != nil {
		t.Fatal(err)
	}
	if err := closed.Set("k", "v"); err != nil {
		t.Fatal(err)
	}
	_ = closed.Close()
	if _, err := closed.Get("k"); codeOf(t, err) != "handle_closed" {
		t.Fatalf("closed class Get code = %s (%v)", codeOf(t, err), err)
	}

	// A zero value was never constructed: it holds no handle, so a call is Rust's closed-handle error and nothing is created behind it.
	if _, err := zeroClass.Get("k"); codeOf(t, err) != "handle_closed" {
		t.Fatalf("zero class Get code = %s (%v)", codeOf(t, err), err)
	}

	var nilCancel *ish.Cancellation
	nilCancel.Cancel()
	if nilCancel.IsCancelled() {
		t.Fatal("nil cancellation should not be cancelled")
	}
	unsub, err := nilCancel.OnCancel(func() {})
	if err != nil || unsub() != nil {
		t.Fatalf("a nil cancellation refused a callback: %v", err)
	}

	zeroCancel := &ish.Cancellation{}
	var fired atomic.Int64
	zeroCancel.OnCancel(func() { fired.Add(1) })
	zeroCancel.Cancel()
	if !zeroCancel.IsCancelled() || fired.Load() != 1 {
		t.Fatalf("zero cancellation: cancelled=%v fired=%d", zeroCancel.IsCancelled(), fired.Load())
	}
	zeroTimeout := 0.0
	if cancelled, err := zeroCancel.Wait(&zeroTimeout); err != nil || !cancelled {
		t.Fatalf("zero cancellation Wait: %v %v", cancelled, err)
	}
}

// There is no explicit-library-path option in 0.2.0: the path comes from ISH_NATIVE_LIBRARY (sdks/generator/targets/native_library.py).
// A NUL byte in that path is the catalogue's nul_byte error, raised typed.
func TestNulInExplicitLibraryPathReturnsInvalidArgument(t *testing.T) {
	load(t)
	_, failure := native.Locate("bad\x00path")
	if failure == nil || failure.Code != "nul_byte" {
		t.Fatalf("ISH_NATIVE_LIBRARY with a NUL: %v", failure)
	}
	typed := core.LoaderHostError(failure)
	if code := codeOf(t, typed); code != "nul_byte" {
		t.Fatalf("code = %s (%v)", code, typed)
	}
	if _, ok := errors.AsType[*isherrors.NativeCallError](typed); !ok {
		t.Fatalf("not a NativeCallError: %T", typed)
	}
	if _, failure := native.Locate("  /no/such/libish_core.dylib  "); failure == nil || failure.Code != "library_not_found" {
		t.Fatalf("a missing ISH_NATIVE_LIBRARY file: %v", failure)
	}
}

func TestStreamErrorPreservesHostCause(t *testing.T) {
	model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{}, isherrors.NewError("model boom", nil, nil, nil)
	}
	stream, err := ish.Agent{ModelHandler: model}.Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = stream.Close() }()
	var streamErr error
	for {
		event, nextErr := stream.Next()
		if nextErr != nil {
			streamErr = nextErr
			break
		}
		if event == nil {
			break
		}
	}
	if streamErr == nil {
		_, streamErr = stream.Result()
	}
	if streamErr == nil {
		t.Fatal("expected stream error")
	}
	cause := errors.Unwrap(streamErr)
	if cause == nil || !strings.Contains(cause.Error(), "model boom") {
		t.Fatalf("expected host cause 'model boom', got %v (err=%v)", cause, streamErr)
	}
}

// A carried member comes from the class as it is (api.json methods[].carried): the run request's own url, which Rust always receives, neither
// replaces nor is needed beside the class's.
func TestACarriedMemberIsTheClassesOwnAndTheRequestsIsNeverSent(t *testing.T) {
	load(t)
	address := "http://127.0.0.1:1/agent"
	_, err := ish.RemoteAgent{URL: &address}.Run("hello")
	if err == nil || strings.Contains(err.Error(), "requires url") {
		t.Fatalf("the class's url was not sent: %v", err)
	}
	// An error names a URL's host and port only, so the two differ by port.
	_, err = ish.RemoteAgent{URL: &address}.RunWith("hello", types.RemoteAgentRunRequest{URL: "http://127.0.0.1:2/other"})
	if err == nil || !strings.Contains(err.Error(), "127.0.0.1:1/") || strings.Contains(err.Error(), "127.0.0.1:2/") {
		t.Fatalf("the class's url did not stand: %v", err)
	}
	_, err = ish.RemoteAgent{}.Run("hello")
	if err == nil || !strings.Contains(err.Error(), "requires url") {
		t.Fatalf("a class without a url must be refused by Rust: %v", err)
	}
}

// `extra` is sent as given and Rust folds it beside the known members of an open type: an unknown key reaches Rust's request (which accepts
// it), and a key that is already a member is Rust's invalid_argument (the SDK does not merge).
func TestExtraIsSentAsGivenAndRustRefusesACollision(t *testing.T) {
	load(t)
	plan, err := ish.NewPlan()
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = plan.Close() }()
	step := types.PlanStepUpdate{ID: "s1", Title: "t", Extra: map[string]any{"unknown_member": 1}}
	if _, err := plan.UpdateSteps([]types.PlanStepUpdate{step}); err != nil {
		t.Fatalf("an unknown extra member must be accepted: %v", err)
	}
	step.Extra = map[string]any{"id": "b"}
	_, err = plan.UpdateSteps([]types.PlanStepUpdate{step})
	if err == nil || codeOf(t, err) != "invalid_argument" {
		t.Fatalf("a colliding extra member must be refused by Rust: %v", err)
	}
}

// A text or a member name is sent as it is, whatever it looks like, and a non-finite number beside it is still Rust's to refuse.
func TestATextIsSentAsItIsWhateverItLooksLike(t *testing.T) {
	load(t)
	context, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer context.Close()
	for _, text := range []string{"\x00ish:NaN\x00", "\x00ish:+Inf\x00", "\x00ish:-Inf\x00", "\x00ish:invalid\x00", "1e+9001", `"1e+9002" \ 1e+9003`} {
		want := map[string]any{text: []any{text}}
		if _, err := context.Set(text, want); err != nil {
			t.Fatal(err)
		}
		got, err := context.Get(text)
		if err != nil || got == nil || fmt.Sprint(got.Value) != fmt.Sprint(want) {
			t.Fatalf("%q = %#v, %v", text, got, err)
		}
		for _, number := range []float64{math.NaN(), math.Inf(1), math.Inf(-1)} {
			if _, err := context.Set(text, map[string]any{text: []any{text, number}}); err == nil || codeOf(t, err) != "invalid_argument" {
				t.Fatalf("set %v = %v", number, err)
			}
		}
	}
}

func TestAnOpenThatAnswersWithoutAHandleIsRefused(t *testing.T) {
	for _, answer := range []string{`{"ok":true,"data":{}}`, `{"ok":true,"data":{"handle":""}}`, `{"ok":true,"data":null}`} {
		session := core.NewSession(nil, nil, nil, false, nil)
		_, err := core.OpenOn[any](func(string, uintptr, uint32) (string, bool) { return answer, true }, map[string]any{}, session)
		var typed interface{ Code() *string }
		if !errors.As(err, &typed) || typed.Code() == nil || *typed.Code() != "no_handle" {
			t.Fatalf("%s: %v", answer, err)
		}
	}
}

func TestTypedErrorDetailsFollowTheCatalogue(t *testing.T) {
	if err := core.LoadNative(); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		details string
		present bool
	}{
		{`{"reason":"r","total_tokens":7,"total_cost_usd":0.5,"kind":4}`, true},
		{`{"kind":"x"}`, false},
	} {
		_, err := core.OpenEnvelope(`{"ok":false,"error":"x","code":"budget_exceeded","details":`+c.details+`}`, true)
		var raised *isherrors.BudgetExceededError
		if !errors.As(err, &raised) {
			t.Fatalf("unexpected error: %v", err)
		}
		if (raised.Details != nil) != c.present { // a required member is missing: no typed details
			t.Fatalf("details: %#v", raised.Details)
		}
		if c.present && (raised.Details.Reason != "r" || raised.Details.TotalTokens != 7 || raised.Details.TotalCostUsd != 0.5 || raised.Details.Kind != nil) {
			t.Fatalf("details: %#v", raised.Details)
		}
	}
}

func TestNulInLoadedNativeArgumentUsesCatalogueError(t *testing.T) {
	load(t)
	err := core.RefuseNul("bad\x00name")
	if codeOf(t, err) != "nul_byte" || err.Error() != core.HostError("nul_byte", nil, nil).Error() {
		t.Fatalf("unexpected native argument error: %v", err)
	}
}

func TestConstructedTypedErrorUsesCoreDetails(t *testing.T) {
	load(t)
	err := isherrors.NewBudgetExceededError("budget", isherrors.BudgetExceededDetails{Reason: "r", TotalTokens: 7, TotalCostUsd: 0.5})
	if err.Details == nil || err.Details.Reason != "r" || err.Details.TotalTokens != 7 || err.Details.TotalCostUsd != 0.5 {
		t.Fatalf("typed details: %#v", err.Details)
	}
}

func TestADateIsRefusedByTheCore(t *testing.T) {
	_, err := core.Encode(time.Unix(0, 0))
	if codeOf(t, err) != "encode_failed" {
		t.Fatalf("date: %v", err)
	}
}

func TestInvalidTextIsRefusedByTheCore(t *testing.T) {
	ctx, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer ctx.Close()
	for _, value := range []any{"bad\xff", map[string]any{"bad\xff": 1}} {
		if _, err := ctx.Set("k", value); err == nil || codeOf(t, err) != "invalid_argument" {
			t.Fatalf("value: %v", err)
		}
	}
}
