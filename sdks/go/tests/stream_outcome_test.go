// How a stream ends when its run fails or is cancelled, the same in every SDK: the loop ends with no error after the events, and Result reports
// the run's own outcome (its failure with its code and message, or the response with stop reason cancelled). A session turn that fails ends its
// prompt stream and the session's event stream with turn_end (stop reason error, the failure's message).
package tests

import (
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"
	"weak"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func failingModel(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
	return types.ModelResponse{}, errors.New("the model is down")
}

// requireRunFailure checks the Result of a stream whose run failed: the run's own failure, with its code and message.
func requireRunFailure(t *testing.T, err error, message string) {
	t.Helper()
	if err == nil {
		t.Fatal("the result of a failed run succeeded")
	}
	if code := codeOf(t, err); code != "model_failure" || !strings.Contains(err.Error(), message) {
		t.Fatalf("the result of a failed run: %s %v", code, err)
	}
}

func TestAFailedStreamedRunEndsTheLoopAndItsResultReportsTheFailure(t *testing.T) {
	load(t)
	stream, err := (ish.Agent{ModelHandler: failingModel}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	events := 0
	for _, err := range stream.Events() {
		if err != nil {
			t.Fatalf("the loop over a failed run yielded an error: %v", err)
		}
		events++
	}
	if events != 0 {
		t.Fatalf("the stream of a failed run delivered %d events", events)
	}
	_, err = stream.Result()
	requireRunFailure(t, err, "the model is down")
}

func TestACancelledStreamedRunEndsTheLoopAndItsResultIsCancelled(t *testing.T) {
	load(t)
	cancellation := must(ish.NewCancellation())
	model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		cancellation.Cancel()
		return types.ModelResponse{Content: new("done")}, nil
	}
	stream, err := (ish.Agent{ModelHandler: model}).StreamWith("x", types.AgentRunRequest{Cancellation: cancellation})
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	for _, err := range stream.Events() {
		if err != nil {
			t.Fatalf("the loop over a cancelled run yielded an error: %v", err)
		}
	}
	response, err := stream.Result()
	if err != nil || response.StopReason != types.StopReasonCancelled {
		t.Fatalf("the result of a cancelled run: %v %v", response.StopReason, err)
	}
}

// failingModelServer is a loopback model server that refuses every request (HTTP 400): a session turn fails.
func failingModelServer(t *testing.T) map[string]any {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusBadRequest)
		fmt.Fprint(w, `{"error":{"message":"the provider is down","type":"invalid_request_error"}}`)
	}))
	t.Cleanup(server.Close)
	return map[string]any{"provider": "openai_chat", "name": "fixture", "base_url": server.URL + "/v1", "api_key": "fixture", "retry_attempts": 0}
}

func TestAFailedSessionTurnEndsItsStreamsWithTurnEndAndItsResultReportsTheFailure(t *testing.T) {
	load(t)
	session, err := ish.Agent{ModelConfig: failingModelServer(t)}.StartSession()
	if err != nil {
		t.Fatal(err)
	}
	defer session.Close()
	turn, err := session.Prompt("x")
	if err != nil {
		t.Fatal(err)
	}
	defer turn.Close()
	var last types.StreamEvent
	for event, err := range turn.Events() {
		if err != nil {
			t.Fatalf("the loop over a failed turn yielded an error: %v", err)
		}
		last = event
	}
	data, _ := last.Data.(map[string]any)
	if last.EventType != "turn_end" || data["stop_reason"] != "error" || !strings.Contains(fmt.Sprint(data["message"]), "the provider is down") {
		t.Fatalf("the last event of a failed turn: %s %v", last.EventType, last.Data)
	}
	_, err = turn.Result()
	requireRunFailure(t, err, "the provider is down")
	log, err := session.Events()
	if err != nil {
		t.Fatal(err)
	}
	defer log.Close()
	var ended map[string]any
	for event, err := range log.Events() {
		if err != nil {
			t.Fatalf("the session's event loop yielded an error: %v", err)
		}
		if event.Kind == "turn_end" {
			ended = event.Payload
			break
		}
	}
	if ended == nil || ended["stop_reason"] != "error" || !strings.Contains(fmt.Sprint(ended["message"]), "the provider is down") {
		t.Fatalf("turn_end in the session's event stream: %v", ended)
	}
}

// failedStream streams a run whose model fails with an error the caller can watch being collected.
//
//go:noinline
func failedStream(t *testing.T) (*ish.AgentStream, weak.Pointer[boom]) {
	t.Helper()
	raised := make(chan weak.Pointer[boom], 1)
	model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		err := &boom{text: "the model is down"}
		raised <- weak.Make(err)
		return types.ModelResponse{}, err
	}
	stream, err := (ish.Agent{ModelHandler: model}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	if event, err := stream.Next(); event != nil || err != nil {
		t.Fatalf("the stream of a failed run: %v, %v", event, err)
	}
	return stream, <-raised
}

// A failed run's error is kept for the result to name as its cause; a closed stream has no result, so it keeps nothing and delivers nothing.
func TestAClosedStreamKeepsNothingAndDeliversNothing(t *testing.T) {
	load(t)
	stream, raised := failedStream(t)
	collect()
	if raised.Value() == nil {
		t.Fatal("the error of the failed run was dropped before its stream was closed")
	}
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
	if event, err := stream.Next(); event != nil || err == nil || codeOf(t, err) != "stream_closed" {
		t.Fatalf("a pull after the close: %v, %v", event, err)
	}
	for deadline := time.Now().Add(5 * time.Second); raised.Value() != nil && time.Now().Before(deadline); {
		collect()
	}
	if raised.Value() != nil {
		t.Fatal("a closed stream keeps the error of its failed run")
	}
	runtime.KeepAlive(stream)
}

// An event that cannot be decoded fails the pull that took it, once; the next pull goes on behind it.
func TestAnEventThatCannotBeDecodedFailsItsPullOnly(t *testing.T) {
	load(t)
	texts := []string{"a", "b", "c"}
	stream, err := ish.Agent{ModelHandler: streamingModel(texts...)}.Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	for event, err := stream.Next(); event.Data != "a"; event, err = stream.Next() {
		if err != nil {
			t.Fatal(err)
		}
	}
	pulls := *(**core.Pulls)(reflect.ValueOf(stream).Elem().FieldByName("pulls").Addr().UnsafePointer())
	if event, err := core.NextEvent[[]int](pulls, pulls.Turn(), nil, false); event != nil || err == nil {
		t.Fatalf("a pull of an event of another shape: %v, %v", event, err)
	}
	if event, err := stream.NextAsync().Wait(); err != nil || event.Data != "c" {
		t.Fatalf("the pull behind it: %+v, %v", event, err)
	}
}

func TestEveryCloseOfAStreamAsksRustWhatFollows(t *testing.T) {
	trace := os.Getenv("ISH_ABI_UNION_TRACE_FILE")
	if os.Getenv("ISH_ASKS_CHILD") == "" {
		child := exec.Command(os.Args[0], "-test.run=^TestEveryCloseOfAStreamAsksRustWhatFollows$")
		child.Env = append(os.Environ(), "ISH_ASKS_CHILD=1", "ISH_ABI_UNION_TRACE_FILE="+filepath.Join(t.TempDir(), "unions.txt"))
		if out, err := child.CombinedOutput(); err != nil {
			t.Fatalf("%v\n%s", err, out)
		}
		return
	}
	asked := func() int {
		text, err := os.ReadFile(trace)
		if err != nil {
			t.Fatal(err)
		}
		return strings.Count(string(text), "StreamDisposition\t")
	}
	stream := func() *ish.AgentStream {
		opened, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
		if err != nil {
			t.Fatal(err)
		}
		return opened
	}
	if err := stream().Close(); err != nil {
		t.Fatal(err)
	}
	closed := asked()
	for range stream().Events() {
		break
	}
	left := asked()
	read := stream()
	for range read.Events() {
	}
	if _, err := read.Result(); err != nil {
		t.Fatal(err)
	}
	if answered := asked(); closed != 1 || left != 2 || answered != 4 {
		t.Fatalf("asked %d after Close, %d after a loop was left, %d after a result", closed, left, answered)
	}
}

// What follows is Rust's to say: a failure to ask is Close's error when nothing else failed, and a warning beside the error that is on its way, as in every SDK.
// Rust fails the question in a child process.
func TestAFailedFollowIsRaisedOnlyWhenNothingElseFailed(t *testing.T) {
	hooked := os.Getenv("ISH_TEST_HOOK_LIBRARY")
	if hooked == "" {
		t.Fatal("ISH_TEST_HOOK_LIBRARY is not set")
	}
	for _, part := range []string{"follow", "follow-close", "follow-pull"} {
		fault := "union.StreamDisposition"
		if part == "follow-pull" {
			fault = "agent.stream.advance," + fault
		}
		command := exec.Command(os.Args[0], "-test.run=^TestFollowFaultChild$", "-test.v")
		command.Env = append(os.Environ(), "ISH_TEST_FOLLOW_FAULT_CHILD="+part, "ISH_NATIVE_LIBRARY="+hooked, "ISH_ABI_FAULT_INJECT="+fault)
		output, err := command.CombinedOutput()
		if err != nil || !strings.Contains(string(output), "--- PASS: TestFollowFaultChild") {
			t.Fatalf("the child (%s): %v\n%s", part, err, output)
		}
		warned := strings.Count(string(output), "ish: warning: an error nobody was waiting for")
		if part == "follow" && warned != 0 || part == "follow-close" && warned != 1 || part == "follow-pull" && warned == 0 {
			t.Fatalf("the child (%s) warned %d times:\n%s", part, warned, output)
		}
	}
}

// TestFollowFaultChild is the child's part of TestAFailedFollowIsRaisedOnlyWhenNothingElseFailed.
func TestFollowFaultChild(t *testing.T) {
	part := os.Getenv("ISH_TEST_FOLLOW_FAULT_CHILD")
	if part == "" {
		t.Skip("run by TestAFailedFollowIsRaisedOnlyWhenNothingElseFailed")
	}
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	if part == "follow-pull" {
		var failed []error
		for _, err := range stream.Events() {
			failed = append(failed, err)
		}
		if len(failed) != 1 || failed[0] == nil || !strings.Contains(failed[0].Error(), "agent.stream.advance") {
			t.Fatalf("the pull's error: %v", failed)
		}
		return
	}
	if part == "follow-close" {
		pulls := *(**core.Pulls)(reflect.ValueOf(stream).Elem().FieldByName("pulls").Addr().UnsafePointer())
		cell := *(**core.HandleCell)(reflect.ValueOf(pulls).Elem().FieldByName("stream").Addr().UnsafePointer())
		id, err := cell.ID()
		if err != nil {
			t.Fatal(err)
		}
		if _, err := core.NativeCall("handle.close", fmt.Sprintf(`{"handle":%q}`, id)); err != nil {
			t.Fatal(err)
		}
		if err := stream.Close(); codeOf(t, err) != "stream_closed" {
			t.Fatalf("a failed close whose outcome Rust could not be asked about: %v", err)
		}
		return
	}
	if err := stream.Close(); err == nil || !strings.Contains(err.Error(), "union.StreamDisposition") {
		t.Fatalf("a close whose outcome Rust could not be asked about: %v", err)
	}
}

// sessionFailures is what the session of a stream keeps of its handlers' errors.
func sessionFailures(stream *ish.AgentStream) *map[uint64]error {
	session := *(**core.Session)(reflect.ValueOf(stream).Elem().FieldByName("session").Addr().UnsafePointer())
	return (*map[uint64]error)(reflect.ValueOf(session).Elem().FieldByName("failures").Addr().UnsafePointer())
}

// keepingStream is a stream whose session keeps one handler's error.
func keepingStream(t *testing.T) *ish.AgentStream {
	t.Helper()
	load(t)
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	(*sessionFailures(stream))[1<<40] = errors.New("kept by the host")
	return stream
}

func TestAFailedLoopPullKeepsWhatTheSessionKeptUntilTheClose(t *testing.T) {
	stream := keepingStream(t)
	pulls := *(**core.Pulls)(reflect.ValueOf(stream).Elem().FieldByName("pulls").Addr().UnsafePointer())
	cell := *(**core.HandleCell)(reflect.ValueOf(pulls).Elem().FieldByName("stream").Addr().UnsafePointer())
	id, err := cell.ID()
	if err != nil {
		t.Fatal(err)
	}
	// released behind the SDK's back: the loop's pull is refused
	if _, err := core.NativeCall("handle.close", fmt.Sprintf(`{"handle":%q}`, id)); err != nil {
		t.Fatal(err)
	}
	failed := 0
	for _, err := range stream.Events() {
		if err != nil {
			failed++
		}
	}
	if failed != 1 || len(*sessionFailures(stream)) != 1 {
		t.Fatalf("%d failures of the loop; kept after them: %v", failed, *sessionFailures(stream))
	}
	if err := stream.Close(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("the close: %v", err)
	}
	if kept := *sessionFailures(stream); len(kept) != 0 {
		t.Fatalf("kept after the close: %v", kept)
	}
}

func TestLeavingALoopEarlyDropsWhatTheSessionKept(t *testing.T) {
	stream := keepingStream(t)
	for range stream.Events() {
		break
	}
	if kept := *sessionFailures(stream); len(kept) != 0 {
		t.Fatalf("kept after the loop was left: %v", kept)
	}
}

// Close waits for no callback of the run: it returns while a tool still waits, and the tool's late answer does no harm.
func TestCloseReturnsWhileAToolCallbackStillWaits(t *testing.T) {
	load(t)
	started, release, answered := make(chan struct{}), make(chan struct{}), make(chan struct{})
	tool := ish.Tool{Name: "echo", Description: "Echo", Parameters: "text: string",
		Function: func(map[string]any, *ish.Cancellation) (any, error) {
			close(started)
			<-release
			defer close(answered)
			return "late", nil
		}}
	var calls atomic.Int64
	stream, err := (ish.Agent{Tools: []ish.Tool{tool}, ModelHandler: hostModel(&calls)}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	pulled := make(chan struct{})
	go func() {
		defer close(pulled)
		for range stream.Events() {
		}
	}()
	within := func(done <-chan struct{}, what string) {
		t.Helper()
		select {
		case <-done:
		case <-time.After(30 * time.Second):
			t.Fatal("timed out waiting for " + what)
		}
	}
	within(started, "the tool")
	closed := make(chan error, 1)
	go func() { closed <- stream.Close() }()
	select {
	case err := <-closed:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("Close waits for the tool callback")
	}
	close(release)
	within(answered, "the tool's answer")
	within(pulled, "the loop")
	if _, err := stream.Result(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("the result: %v", err)
	}
}

// A tool handler that closes the stream its loop reads: the loop ends, cleanly or with stream_closed, and the result is refused as of a closed stream.
func TestAToolHandlerClosesTheStreamItsLoopReads(t *testing.T) {
	load(t)
	var stream *ish.AgentStream
	ready := make(chan struct{})
	tool := ish.Tool{Name: "echo", Description: "Echo", Parameters: "text: string",
		Function: func(map[string]any, *ish.Cancellation) (any, error) {
			<-ready
			return "closed", stream.Close()
		}}
	var calls atomic.Int64
	stream, err := (ish.Agent{Tools: []ish.Tool{tool}, ModelHandler: hostModel(&calls)}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	pulled := make(chan error, 1)
	go func() {
		var failed error
		for _, err := range stream.Events() {
			if err != nil {
				failed = err
			}
		}
		pulled <- failed
	}()
	close(ready)
	select {
	case err := <-pulled:
		if err != nil && codeOf(t, err) != "stream_closed" {
			t.Fatalf("the loop: %v", err)
		}
	case <-time.After(60 * time.Second):
		t.Fatal("the loop did not end")
	}
	if _, err := stream.Result(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("the result: %v", err)
	}
}
