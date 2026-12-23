// How a stream ends when its run fails or is cancelled, the same in every SDK: the loop ends with no error after the events, and Result reports
// the run's own outcome (its failure with its code and message, or the response with stop reason cancelled). A session turn that fails ends its
// prompt stream and the session's event stream with turn_end (stop reason error, the failure's message).
package tests

import (
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"reflect"
	"runtime"
	"strings"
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
	cancellation := ish.NewCancellation()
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
