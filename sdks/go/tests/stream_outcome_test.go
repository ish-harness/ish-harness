// How a stream ends when its run fails or is cancelled, the same in every SDK: the loop ends with no error after the events, and Result reports
// the run's own outcome (its failure with its code and message, or the response with stop reason cancelled). A session turn that fails ends its
// prompt stream and the session's event stream with turn_end (stop reason error, the failure's message).
package tests

import (
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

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
