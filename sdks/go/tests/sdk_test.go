// Behaviour of the generated Go SDK against the in-process core (the Go form of crates/ish-harness/tests/sdk.rs).
package tests

import (
	"errors"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func open(t *testing.T) ish.IshClient {
	t.Helper()
	client, err := ish.NewIshClient(ish.ClientOptions{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })
	return client
}

func sha(text string) ish.CryptoSha256Request { return ish.CryptoSha256Request{Text: &text} }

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
	response, err := open(t).CryptoSha256(sha("abc"))
	if err != nil {
		t.Fatal(err)
	}
	if val(response.Sha256) != "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" {
		t.Fatalf("sha256 = %s", val(response.Sha256))
	}
}

func TestClosedClientFailsWithRustsError(t *testing.T) {
	client := open(t)
	for range 2 {
		if err := client.Close(); err != nil {
			t.Fatal(err)
		}
	}
	_, err := client.CryptoSha256(ish.CryptoSha256Request{})
	if code := codeOf(t, err); code != "client_closed" {
		t.Fatalf("code = %s", code)
	}
	if err.Error() != "the ISH client is closed" {
		t.Fatalf("message = %q", err.Error())
	}
	var closed *ish.ClientClosedError
	if !errors.As(err, &closed) {
		t.Fatalf("not a ClientClosedError: %T", err)
	}
}

func TestRustRefusesANonFiniteNumber(t *testing.T) {
	nan := 0.0
	nan /= nan
	_, err := open(t).AgentRun(ish.AgentRunRequest{Timeout: &nan}, ish.AgentHandlers{}, nil)
	if code := codeOf(t, err); code != "invalid_argument" || !strings.Contains(err.Error(), "non-finite") {
		t.Fatalf("code = %s (%v)", code, err)
	}
}

func TestFacadeOwnsItsHandleAndCloseIsIdempotent(t *testing.T) {
	client := open(t)
	scratch, err := ish.Scratchpad{}.Create(client, ish.ScratchpadCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	if id, err := scratch.HandleID(); err != nil || id == "" {
		t.Fatalf("handle %q %v", id, err)
	}
	for range 2 {
		if err := scratch.Close(); err != nil {
			t.Fatal(err)
		}
	}
	_, err = scratch.HandleID()
	if code := codeOf(t, err); code != "handle_closed" {
		t.Fatalf("code = %s", code)
	}
}

func TestAsyncFormMatchesBlockingForm(t *testing.T) {
	client := open(t)
	blocking, err := client.CryptoSha256(sha("abc"))
	if err != nil {
		t.Fatal(err)
	}
	asynchronous, err := client.CryptoSha256Async(sha("abc")).Wait()
	if err != nil {
		t.Fatal(err)
	}
	if val(blocking.Sha256) != val(asynchronous.Sha256) {
		t.Fatalf("%v != %v", blocking, asynchronous)
	}
}

func hostModel(calls *atomic.Int64) ish.ModelHandler {
	return ish.ModelHandler{}.Blocking(func(request ish.HostModelRequest, _ *ish.ModelChunks, _ *ish.Cancellation) (ish.ModelResponse, error) {
		n := calls.Add(1) - 1
		for _, message := range request.Messages {
			if val(message.Role) == "tool" {
				n = 1
			}
		}
		if n == 0 {
			id, name := "call_1", "echo"
			return ish.ModelResponse{ToolCalls: []ish.ToolCall{{Id: &id, Name: &name, Arguments: map[string]any{"text": "hi"}}}}, nil
		}
		content := "done"
		return ish.ModelResponse{Content: &content}, nil
	})
}

func echoTool(f func(name string, arguments any) (any, error)) ish.HostTool {
	name, description := "echo", "Echo"
	handler := ish.ToolHandler{}.Blocking(func(name string, arguments any, _ *ish.Cancellation) (any, error) { return f(name, arguments) })
	return ish.HostTool{
		Descriptor: &ish.ToolDescriptor{Name: &name, Description: &description, Parameters: map[string]any{}},
		Handler:    &handler,
	}
}

func prompt(text string) ish.AgentRunRequest { return ish.AgentRunRequest{UserPrompt: &text} }

func TestAgentRunServesHostToolsAndAHostModel(t *testing.T) {
	var calls, seen atomic.Int64
	model := hostModel(&calls)
	handlers := ish.AgentHandlers{
		Tools: []ish.HostTool{echoTool(func(name string, _ any) (any, error) {
			if name != "echo" {
				t.Errorf("tool name %q", name)
			}
			seen.Add(1)
			return "echoed", nil
		})},
		Model: &model,
	}
	response, err := open(t).AgentRun(prompt("say hi"), handlers, nil)
	if err != nil {
		t.Fatal(err)
	}
	if val(response.Content) != "done" || val(response.ToolCallsCount) != 1 || seen.Load() != 1 {
		t.Fatalf("content %q tools %d seen %d", val(response.Content), response.ToolCallsCount, seen.Load())
	}
}

func TestFailingHostToolReportsItsOwnMessage(t *testing.T) {
	var calls atomic.Int64
	model := hostModel(&calls)
	handlers := ish.AgentHandlers{
		Tools: []ish.HostTool{echoTool(func(string, any) (any, error) { return nil, errors.New("boom") })},
		Model: &model,
	}
	request := prompt("x")
	raise := ish.ToolErrorPolicyRaise
	request.ToolErrors = &raise
	_, err := open(t).AgentRun(request, handlers, nil)
	if code := codeOf(t, err); code != "host_callback_failed" {
		t.Fatalf("code = %s (%v)", code, err)
	}
	if !strings.Contains(err.Error(), "boom") {
		t.Fatalf("message = %q", err.Error())
	}
}

func TestAgentStreamIteratesEventsAndReturnsTheResult(t *testing.T) {
	var calls atomic.Int64
	calls.Store(1)
	model := hostModel(&calls)
	stream, err := open(t).AgentStream(prompt("x"), ish.AgentHandlers{Model: &model}, nil)
	if err != nil {
		t.Fatal(err)
	}
	events := 0
	for _, err := range stream.Iter() {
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
	if err != nil || result == nil || val(result.Content) != "done" {
		t.Fatalf("result %v %v", result, err)
	}
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestCancellationFiresItsCallbacksOnceAndUnsubscribes(t *testing.T) {
	cancellation := ish.NewCancellation()
	var fired, removed atomic.Int64
	cancellation.OnCancel(func() { fired.Add(1) })
	unsubscribe := cancellation.OnCancel(func() { removed.Add(1) })
	unsubscribe()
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
	client := open(t)
	bus, err := ish.EventBus{}.Create(client, ish.EventsCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer bus.Close()
	cancellation := ish.NewCancellation()
	cancellation.Cancel()
	pattern := "*"
	subscribed, err := bus.Subscribe(ish.EventsSubscribeRequest{Pattern: &pattern})
	if err != nil {
		t.Fatal(err)
	}
	_, err = bus.Poll(ish.EventsPollRequest{Subscription: subscribed.Subscription}, cancellation)
	if code := codeOf(t, err); code != "stream_cancelled" {
		t.Fatalf("code = %s (%v)", code, err)
	}
}

// val is the value of an optional member (zero when unset).
func val[T any](p *T) T {
	var zero T
	if p != nil {
		return *p
	}
	return zero
}

func TestZeroValueClientAndCancellationDoNotPanic(t *testing.T) {
	_ = open(t)
	var zeroClient ish.IshClient
	if !zeroClient.IsClosed() {
		t.Fatal("zero client should report closed")
	}
	if err := zeroClient.Close(); err != nil {
		t.Fatalf("zero client Close: %v", err)
	}
	if _, err := zeroClient.AbiVersion(); codeOf(t, err) != "client_closed" {
		t.Fatalf("zero client AbiVersion code = %s (%v)", codeOf(t, err), err)
	}

	var nilCancel *ish.Cancellation
	nilCancel.Cancel()
	if nilCancel.IsCancelled() {
		t.Fatal("nil cancellation should not be cancelled")
	}
	unsub := nilCancel.OnCancel(func() {})
	unsub()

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

func TestNulInExplicitLibraryPathReturnsInvalidArgument(t *testing.T) {
	bad := "bad\x00path"
	_, err := ish.NewIshClient(ish.ClientOptions{NativeLibrary: &bad})
	if code := codeOf(t, err); code != "invalid_argument" {
		t.Fatalf("code = %s (%v)", code, err)
	}
}

func TestStreamErrorPreservesHostCause(t *testing.T) {
	model := ish.ModelHandler{}.Blocking(func(_ ish.HostModelRequest, _ *ish.ModelChunks, _ *ish.Cancellation) (ish.ModelResponse, error) {
		return ish.ModelResponse{}, ish.NewError("model boom", nil, nil, nil)
	})
	stream, err := open(t).AgentStream(prompt("x"), ish.AgentHandlers{Model: &model}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = stream.Close() }()
	var streamErr error
	for _, iterErr := range stream.Iter() {
		if iterErr != nil {
			streamErr = iterErr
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
