// Behaviour of the generated Go SDK against the in-process core (the Go form of crates/ish-harness/tests/sdk.rs).
package tests

import (
	"context"
	"errors"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func open(t *testing.T) ish.IshClient {
	t.Helper()
	client, err := ish.OpenIshClient(ish.ClientOptions{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = client.Close() })
	return client
}

func sha(text string) ish.CryptoSha256Request { return ish.CryptoSha256Request{Text: &text} }

func codeOf(t *testing.T, err error) string {
	t.Helper()
	var typed interface{ Code() string }
	if !errors.As(err, &typed) {
		t.Fatalf("not an ISH error: %v", err)
	}
	return typed.Code()
}

func TestOperationReturnsItsTypedResponse(t *testing.T) {
	response, err := open(t).CryptoSha256(sha("abc"))
	if err != nil {
		t.Fatal(err)
	}
	if response.Sha256 != "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" {
		t.Fatalf("sha256 = %s", response.Sha256)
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
	_, err := open(t).AgentRun(context.Background(), ish.AgentRunRequest{Timeout: &nan}, ish.AgentHandlers{})
	if code := codeOf(t, err); code != "invalid_argument" {
		t.Fatalf("code = %s (%v)", code, err)
	}
}

func TestFacadeOwnsItsHandleAndCloseIsIdempotent(t *testing.T) {
	client := open(t)
	scratch, err := ish.CreateScratchpad(client, ish.ScratchpadCreateRequest{})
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
	if blocking.Sha256 != asynchronous.Sha256 {
		t.Fatalf("%v != %v", blocking, asynchronous)
	}
}

func hostModel(calls *atomic.Int64) ish.ModelHandler {
	return ish.BlockingModelHandler(func(_ context.Context, request ish.HostModelRequest, _ *ish.ModelChunks) (ish.ModelResponse, error) {
		n := calls.Add(1) - 1
		for _, message := range request.Messages {
			if message.Role != nil && *message.Role == "tool" {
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
	return ish.HostTool{
		Descriptor: ish.ToolDescriptor{Name: &name, Description: &description},
		Handler:    ish.BlockingToolHandler(func(_ context.Context, name string, arguments any) (any, error) { return f(name, arguments) }),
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
	response, err := open(t).AgentRun(context.Background(), prompt("say hi"), handlers)
	if err != nil {
		t.Fatal(err)
	}
	if response.Content != "done" || response.ToolCallsCount != 1 || seen.Load() != 1 {
		t.Fatalf("content %q tools %d seen %d", response.Content, response.ToolCallsCount, seen.Load())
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
	raise := ish.AgentRunRequestToolErrorsRaise
	request.ToolErrors = &raise
	_, err := open(t).AgentRun(context.Background(), request, handlers)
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
	stream, err := open(t).AgentStream(context.Background(), prompt("x"), ish.AgentHandlers{Model: &model})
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
	result, err := stream.Result()
	if err != nil || result == nil || result.Content != "done" {
		t.Fatalf("result %v %v", result, err)
	}
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
}
