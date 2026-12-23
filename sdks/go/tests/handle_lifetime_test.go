// A handle outlives the garbage collection of its SDK object while Rust still uses it: the finalizer tells Rust the SDK no longer refers to the handle
// (`handle.release`), and Rust keeps it until the last session, stream or run that uses it has ended. An explicit close() still closes at once.
package tests

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"runtime"
	"sync"
	"testing"
	"time"
	"weak"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// collect runs the garbage collector until the cleanups of every unreachable handle object have run.
func collect() {
	for range 5 {
		runtime.GC()
		time.Sleep(20 * time.Millisecond)
	}
}

// requireCollected runs the collector and fails the test unless the object behind w was reclaimed: a lifetime test whose object was never
// collected would prove nothing.
func requireCollected[T any](t *testing.T, what string, w weak.Pointer[T]) {
	t.Helper()
	collect()
	if w.Value() != nil {
		t.Fatalf("%s was not collected: the test would prove nothing", what)
	}
}

// contextOpen is whether Rust still serves the context handle (asked by id, so the test holds no reference to the object).
func contextOpen(id string) bool {
	_, err := core.Call[types.ContextHasResponse]("context.has", map[string]any{"handle": id, "key": "plan"})
	return err == nil
}

// mockModel is a loopback model server that streams a `done` reply to every request (a session turn is served by Rust's own model; no provider, no key).
func mockModel(t *testing.T) map[string]any {
	t.Helper()
	return modelServer(t, func() {})
}

// heldModel is a mockModel that holds its reply: asked is closed when a request arrived, and the reply is sent once release is called.
func heldModel(t *testing.T) (model map[string]any, asked <-chan struct{}, release func()) {
	t.Helper()
	arrived, released := make(chan struct{}), make(chan struct{})
	var arrive, let sync.Once
	release = func() { let.Do(func() { close(released) }) }
	model = modelServer(t, func() {
		arrive.Do(func() { close(arrived) })
		select {
		case <-released:
		case <-time.After(60 * time.Second):
		}
	})
	t.Cleanup(release) // registered after the server's: a held request is let go before the server closes
	return model, arrived, release
}

// modelServer is the loopback model server: it streams a `done` reply to every request once beforeReply returns.
func modelServer(t *testing.T, beforeReply func()) map[string]any {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		beforeReply()
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprint(w, `data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"done"}}]}`+"\n\n")
		fmt.Fprint(w, `data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}`+"\n\n")
		fmt.Fprint(w, "data: [DONE]\n\n")
	}))
	t.Cleanup(server.Close)
	return map[string]any{"provider": "openai_chat", "name": "fixture", "base_url": server.URL + "/v1", "api_key": "fixture", "retry_attempts": 0}
}

// startSession starts a session on an agent that borrows a context and returns the session and the context's handle id: the agent and the context
// are temporaries, so once it returns only the session can reach them.
//
//go:noinline
func startSession(t *testing.T, model map[string]any) (*ish.AgentSession, string, weak.Pointer[ish.Context]) {
	t.Helper()
	context, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	id, err := context.ContextHandle()
	if err != nil {
		t.Fatal(err)
	}
	session, err := ish.Agent{Context: context, ModelConfig: model}.StartSession()
	if err != nil {
		t.Fatal(err)
	}
	return session, id, weak.Make(context)
}

func drain(t *testing.T, stream *ish.AgentStream) {
	t.Helper()
	for {
		event, err := stream.Next()
		if err != nil {
			t.Fatal(err)
		}
		if event == nil {
			break
		}
	}
	if response, err := stream.Result(); err != nil || response.Content != "done" {
		t.Fatalf("result = %v, %v", response, err)
	}
}

func TestASessionPromptedAfterItsAgentAndContextAreUnreachableStillWorks(t *testing.T) {
	load(t)
	session, id, context := startSession(t, mockModel(t))
	requireCollected(t, "the context", context)
	if !contextOpen(id) {
		t.Fatal("the context was closed while a session that uses it is alive")
	}
	for range 2 {
		stream, err := session.Prompt("x")
		if err != nil {
			t.Fatal(err)
		}
		collect()
		drain(t, stream)
		if !contextOpen(id) {
			t.Fatal("the context was closed while a session that uses it is alive")
		}
	}
	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestAStreamOfADroppedAgentKeepsItsContext(t *testing.T) {
	load(t)
	open := func() (*ish.AgentStream, weak.Pointer[ish.Context]) {
		context, err := ish.NewContext(ish.ContextOptions{})
		if err != nil {
			t.Fatal(err)
		}
		stream, err := ish.Agent{Context: context, ModelConfig: mockModel(t)}.Stream("x")
		if err != nil {
			t.Fatal(err)
		}
		return stream, weak.Make(context)
	}
	stream, context := open()
	requireCollected(t, "the context", context)
	drain(t, stream)
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
}

// An eval run claims its run through the persistence it was prepared with.
func TestAnEvalRunWorksAfterItsPersistenceIsUnreachable(t *testing.T) {
	load(t)
	prepare := func() (*ish.EvalRun, weak.Pointer[ish.Persistence]) {
		persistence, err := ish.NewPersistence(ish.PersistenceOptions{})
		if err != nil {
			t.Fatal(err)
		}
		run, err := ish.Evaluation.PrepareRunWith([]types.EvalCase{{ID: new("a"), Input: "x"}}, types.EvalRunPrepareRequest{Persistence: persistence, RunID: "run-1"})
		if err != nil {
			t.Fatal(err)
		}
		return run, weak.Make(persistence)
	}
	run, persistence := prepare()
	requireCollected(t, "the persistence", persistence)
	status := types.TerminalStatusFailed
	response, err := run.FinishWith(types.EvalRunFinishRequest{Status: &status})
	if err != nil {
		t.Fatal(err)
	}
	if response.Released == nil || !*response.Released {
		t.Fatalf("finish = %+v", response)
	}
}

func TestAReleasedRunClaimLetsTheRunIDBePreparedAgain(t *testing.T) {
	load(t)
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = persistence.Close() }()
	prepare := func() (*ish.EvalRun, error) {
		return ish.Evaluation.PrepareRunWith([]types.EvalCase{{ID: new("a"), Input: "x"}}, types.EvalRunPrepareRequest{Persistence: persistence, RunID: "run-1"})
	}
	abandoned, err := prepare()
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = abandoned.Close() }()
	if _, err := prepare(); err == nil {
		t.Fatal("a claimed run was prepared a second time")
	}
	for _, want := range []bool{true, false} { // the second release finds nothing claimed
		answer, err := ish.Evaluation.ReleaseRunClaimWith("run-1", types.EvalRunReleaseRequest{Persistence: persistence})
		if err != nil || answer.Released != want || answer.RunID != "run-1" {
			t.Fatalf("release = %+v, %v; want released %v", answer, err, want)
		}
	}
	again, err := prepare()
	if err != nil {
		t.Fatal(err)
	}
	_ = again.Close()
}

func TestClosingAContextASessionUsesTakesEffectAtOnce(t *testing.T) {
	load(t)
	context, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	id, _ := context.ContextHandle()
	session, err := ish.Agent{Context: context, ModelConfig: mockModel(t)}.StartSession()
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = session.Close() }()
	if err := context.Close(); err != nil {
		t.Fatal(err)
	}
	if contextOpen(id) {
		t.Fatal("an explicit close of a context a session uses must close it at once")
	}
	if _, err := context.Get("plan"); err == nil {
		t.Fatal("a closed context answered")
	}
}

// sessionOpen is whether Rust still serves the session handle (asked by id).
func sessionOpen(id string) bool {
	_, err := core.Call[types.SessionConfigResponse]("session.config", map[string]any{"handle": id})
	return err == nil
}

// waitSessionClosed waits until Rust closed the session handle.
func waitSessionClosed(t *testing.T, id string) {
	t.Helper()
	for deadline := time.Now().Add(15 * time.Second); sessionOpen(id); time.Sleep(20 * time.Millisecond) {
		if time.Now().After(deadline) {
			t.Fatal("the released session never closed")
		}
	}
}

// promptOfTemporarySession starts a session (a temporary) and a turn of it; it returns the turn's stream and the session's handle id.
//
//go:noinline
func promptOfTemporarySession(t *testing.T, model map[string]any) (*ish.AgentStream, string, weak.Pointer[ish.AgentSession]) {
	t.Helper()
	session, _, _ := startSession(t, model)
	handle, err := session.AgentSessionHandle()
	if err != nil {
		t.Fatal(err)
	}
	stream, err := session.Prompt("x")
	if err != nil {
		t.Fatal(err)
	}
	return stream, handle, weak.Make(session)
}

// A session released by its handle (its object was collected) stays alive until its running turn's prompt stream is read to the end, closed or
// released. The model holds its reply, so the turn is still running when the session is collected: Rust still has the session then, the
// stream is read to its end once the reply is let go, and the session closes when the stream is closed.
func TestASessionsPromptStreamIsReadToTheEndAfterTheSessionIsUnreachable(t *testing.T) {
	load(t)
	model, asked, release := heldModel(t)
	stream, id, session := promptOfTemporarySession(t, model)
	select {
	case <-asked:
	case <-time.After(20 * time.Second):
		t.Fatal("the turn never reached the model")
	}
	requireCollected(t, "the session", session)
	if !sessionOpen(id) {
		t.Fatal("the session closed under its running turn")
	}
	release()
	drain(t, stream)
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
	waitSessionClosed(t, id)
}

// logOfTemporarySession runs one turn of a session (a temporary) and opens the session's event log from the start; it returns the log and the
// session's handle id.
//
//go:noinline
func logOfTemporarySession(t *testing.T, model map[string]any) (*ish.SessionEventStream, string, weak.Pointer[ish.AgentSession]) {
	t.Helper()
	session, _, _ := startSession(t, model)
	handle, err := session.AgentSessionHandle()
	if err != nil {
		t.Fatal(err)
	}
	turn, err := session.Prompt("x")
	if err != nil {
		t.Fatal(err)
	}
	drain(t, turn)
	_ = turn.Close()
	log, err := session.EventsWith(types.SessionEventsRequest{AfterSequence: new(0)})
	if err != nil {
		t.Fatal(err)
	}
	return log, handle, weak.Make(session)
}

// A session's event log is read through its turn after the session object was collected: the log keeps its session open, which closes when the
// log is closed.
func TestASessionsEventStreamIsReadAfterTheSessionIsUnreachable(t *testing.T) {
	load(t)
	log, id, session := logOfTemporarySession(t, mockModel(t))
	requireCollected(t, "the session", session)
	var kinds []string
	for event, err := range log.Events() {
		if err != nil {
			t.Fatal(err)
		}
		kinds = append(kinds, string(event.Kind))
		if !sessionOpen(id) {
			t.Fatal("the session closed while its log was read")
		}
		if event.Kind == "turn_end" {
			break // leaving the loop closes the log
		}
	}
	if len(kinds) < 3 || kinds[0] != "sandbox_state" || kinds[1] != "turn_start" || kinds[len(kinds)-1] != "turn_end" {
		t.Fatalf("the log of the collected session read %v", kinds)
	}
	waitSessionClosed(t, id)
}
