package tests

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Behaviour fixed after the swap review: stream-handler failures, forward-compatible responses, the handler-timeout
// conversion, the MCP stdio loop and a retryable fleet close.

// A failing stream consumer stops the run: Rust ends it with stream_handler_failed and the consumer's error as Cause.
func TestStreamHandlerFailureEndsTheRunWithStreamHandlerFailed(t *testing.T) {
	c := open(t)
	_, err := c.StreamTo(context.Background(), ish.AgentRequest{
		AgentName: ptr("go-stream-fail"), UserPrompt: ptr("hi"),
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			return map[string]any{"content": "done", "tool_calls": []any{}, "prompt_tokens": 1, "completion_tokens": 1}, nil
		}),
	}, ish.EventFunc(func(ish.StreamEvent) error { return errors.New("on_event exploded") }))
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || ishErr.Code != "stream_handler_failed" {
		t.Fatalf("want an *ish.Error with code stream_handler_failed, got %#v", err)
	}
	if !strings.Contains(ishErr.Error(), "on_event exploded") || ishErr.Unwrap() == nil {
		t.Fatalf("the error carries the handler's message and cause: %+v", ishErr)
	}
}

// The ABI check accepts newer minors, so a newer Rust may add response members: responses decode, requests stay strict.
func TestResponsesIgnoreMembersANewerRustAdds(t *testing.T) {
	var out ish.A2aCreateResponse
	if err := json.Unmarshal([]byte(`{"handle":"a2a_1","added_in_a_newer_minor":{"x":1}}`), &out); err != nil || out.Handle != "a2a_1" {
		t.Fatalf("a response with an extra member must decode: %v %+v", err, out)
	}
	// A response whose operation name contains "request" is still a response.
	var validated ish.ServerValidateRequestResponse
	if err := json.Unmarshal([]byte(`{"allowed":true,"status":200,"new_member":1}`), &validated); err != nil || !validated.Allowed {
		t.Fatalf("server.validate_request's response must tolerate a new member: %v", err)
	}
	var request ish.A2aClearRequest
	if err := json.Unmarshal([]byte(`{"handle":"a2a_1","bogus":1}`), &request); err == nil {
		t.Fatal("requests keep refusing unknown members")
	}
}

// HandlerTimeoutMs is Rust's option as is: Rust rejects a negative bound; zero and positive bounds are accepted.
func TestHandlerTimeoutIsRustsOptionAndRustRejectsNegatives(t *testing.T) {
	agent := ish.HTTPAgentAdapter{Run: func(context.Context, string) (any, error) { return nil, nil }}
	if _, err := ish.NewAgentHttpServer(open(t), agent, ish.HttpServerOptions{HandlerTimeoutMs: ptr(int64(-1))}); err == nil {
		t.Fatal("a negative handler timeout must be rejected by Rust")
	}
	for _, ms := range []int64{0, 1, 2000} {
		server, err := ish.NewAgentHttpServer(open(t), agent, ish.HttpServerOptions{HandlerTimeoutMs: ptr(ms)})
		if err != nil {
			t.Fatalf("%d: %v", ms, err)
		}
		if server.Settings.HandlerTimeoutMs != ms {
			t.Fatalf("%d: resolved %d", ms, server.Settings.HandlerTimeoutMs)
		}
		if _, err := server.Stop(); err != nil {
			t.Fatal(err)
		}
	}
}

// Rust's stdio loop skips blank lines, answers a malformed one with its parse error and keeps serving.
func TestMcpStdioSkipsBlankLinesAndKeepsServing(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-test", "1.0.0")
	var out strings.Builder
	input := "\n\r\n{bad\n" + `{"jsonrpc":"2.0","id":1,"method":"ping"}` + "\r\n"
	if handled, err := s.ServeStdio(context.Background(), strings.NewReader(input), &out); err != nil || handled != 2 {
		t.Fatal(handled, err)
	}
	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 2 || !strings.Contains(lines[0], "-32700") || !strings.Contains(lines[1], `"id":1`) {
		t.Fatalf("want a parse error line for the malformed line and a ping result: %q", out.String())
	}
}

// A failed close leaves the fleet open: Close is retried instead of becoming a silent no-op.
func TestFleetCloseIsRetryableAfterAFailure(t *testing.T) {
	c := open(t)
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"worker": ish.SubagentFunc(func(ctx context.Context, prompt string) (string, error) { return "ok", nil }),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := c.HandleClose(ish.HandleCloseRequest{Handle: fleet.Handle}); err != nil { // the native fleet is gone behind the wrapper's back
		t.Fatal(err)
	}
	for attempt := 0; attempt < 2; attempt++ {
		if err := fleet.Close(); err == nil {
			t.Fatalf("attempt %d: Close must report the native failure again, not pretend the fleet is closed", attempt)
		}
	}
}
