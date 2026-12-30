// The glue a language cannot leave to Rust: a handler's Cancellation, the cleanup of a stream the consumer stops reading, a connector's close
// function and the text a host model streams. The model is the host model handler (no provider, no key).
package tests

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"weak"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// streamingModel answers every model call with the chunks, then "done" as the final reply.
func streamingModel(chunks ...string) func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
	return func(_ types.HostModelRequest, sink *ish.ModelChunks) (types.ModelResponse, error) {
		for _, chunk := range chunks {
			if err := sink.Send(chunk); err != nil {
				return types.ModelResponse{}, err
			}
		}
		return types.ModelResponse{Content: new("done")}, nil
	}
}

// A handler that returns normally was not cancelled: the callbacks it registered with OnCancel are dropped without being called.
func TestAHandlersOnCancelCallbacksDoNotFireOnANormalReturn(t *testing.T) {
	var fired atomic.Bool
	tool := ish.Tool{Name: "echo", Description: "Echo", Parameters: "text: string",
		Function: func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
			cancellation.OnCancel(func() { fired.Store(true) })
			return "started", nil
		}}
	var calls atomic.Int64
	if _, err := (ish.Agent{Tools: []ish.Tool{tool}, ModelHandler: hostModel(&calls)}).Run("x"); err != nil {
		t.Fatal(err)
	}
	time.Sleep(200 * time.Millisecond)
	if fired.Load() {
		t.Fatal("an OnCancel callback ran after the handler returned normally")
	}
}

// A panicking OnCancel callback of a handler that returned normally never runs, so it cannot end the process.
func TestAPanickingOnCancelCallbackOfAReturnedHandlerDoesNotEndTheProcess(t *testing.T) {
	tool := ish.Tool{Name: "echo", Description: "Echo", Parameters: "text: string",
		Function: func(_ map[string]any, cancellation *ish.Cancellation) (any, error) {
			cancellation.OnCancel(func() { panic("cleanup failed") })
			return "started", nil
		}}
	var calls atomic.Int64
	if _, err := (ish.Agent{Tools: []ish.Tool{tool}, ModelHandler: hostModel(&calls)}).Run("x"); err != nil {
		t.Fatal(err)
	}
	time.Sleep(200 * time.Millisecond)
}

// boom is a job handler's failure the test can watch being collected.
type boom struct{ text string }

func (b *boom) Error() string { return b.text }

// A fleet records a job handler's failure as the job's error and no error envelope ever names it: Rust says so in its answer to the failure
// report, and the error object is dropped then, not kept for the life of the fleet.
func TestAFailedHandlersErrorIsDroppedOnceRustSaysNoErrorWillNameIt(t *testing.T) {
	load(t)
	var mu sync.Mutex
	var raised []weak.Pointer[boom]
	worker := ish.Subagent{Name: "worker", Description: "Fails.", Function: func(arguments map[string]any, _ *ish.Cancellation) (any, error) {
		prompt, _ := arguments["prompt"].(string)
		err := &boom{text: "boom " + prompt}
		mu.Lock()
		raised = append(raised, weak.Make(err))
		mu.Unlock()
		return nil, err
	}}
	fleet, err := ish.NewFleet([]ish.Subagent{worker}, ish.FleetOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	var jobs []string
	for _, prompt := range []string{"0", "1", "2"} {
		launched, err := fleet.Launch("worker", prompt)
		if err != nil || launched.Job == nil {
			t.Fatalf("launch %s: %v", prompt, err)
		}
		jobs = append(jobs, launched.Job.JobID)
	}
	if _, err := fleet.Drain(); err != nil {
		t.Fatal(err)
	}
	for _, id := range jobs {
		job, err := fleet.Get(id)
		if err != nil || job == nil || job.Status != "failed" || job.Error == nil || !strings.Contains(*job.Error, "boom") {
			t.Fatalf("job %s = %+v, %v; want a failed job with the handler's message", id, job, err)
		}
	}
	mu.Lock()
	watched := append([]weak.Pointer[boom](nil), raised...)
	mu.Unlock()
	if len(watched) != 3 {
		t.Fatalf("%d handlers failed, want 3", len(watched))
	}
	kept := func() (count int) {
		for _, pointer := range watched {
			if pointer.Value() != nil {
				count++
			}
		}
		return count
	}
	for deadline := time.Now().Add(5 * time.Second); kept() != 0 && time.Now().Before(deadline); {
		collect()
	}
	if count := kept(); count != 0 {
		t.Fatalf("the fleet keeps %d of its handlers' errors", count)
	}
}

// unreadable is an error whose text cannot be read.
type unreadable struct{}

func (unreadable) Error() string { panic("no text") }

// A handler's error whose Error panics is reported by its type: the request is answered and the run ends with that failure.
func TestAFailureWhoseTextCannotBeReadStillAnswersItsRequest(t *testing.T) {
	load(t)
	agent := ish.Agent{ModelHandler: func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{}, unreadable{}
	}}
	_, err := agent.Run("x")
	var typed interface {
		Code() *string
		Message() string
	}
	if err == nil || !errors.As(err, &typed) || typed.Code() == nil || *typed.Code() != "model_failure" || !strings.Contains(typed.Message(), "unreadable") {
		t.Fatalf("run = %v; want model_failure naming the error's type", err)
	}
}

// Cancelling one job of a fleet cancels that job's request only (Rust's __ish_cancel notice for its id; no call's token is cancelled): the
// handler blocked in Cancellation.Wait wakes, keeps running and still answers, and Rust waits for that answer; the handler of the other job
// running beside it is not cancelled.
func TestCancellingOneFleetJobWakesOnlyItsOwnHandlerWhichKeepsRunningAndAnswers(t *testing.T) {
	load(t)
	var mu sync.Mutex
	started := map[string]chan struct{}{"a": make(chan struct{}), "b": make(chan struct{})}
	woke, finished := map[string]bool{}, map[string]bool{}
	worker := ish.Subagent{Name: "worker", Description: "Waits on its cancellation.", Function: func(arguments map[string]any, cancellation *ish.Cancellation) (any, error) {
		prompt, _ := arguments["prompt"].(string)
		close(started[prompt])
		limit := 3.0
		if prompt == "a" {
			limit = 10.0
		}
		cancelled, err := cancellation.Wait(&limit)
		time.Sleep(50 * time.Millisecond) // still running after the notice
		mu.Lock()
		woke[prompt], finished[prompt] = cancelled && err == nil, true
		mu.Unlock()
		return "stopped " + prompt, nil
	}}
	fleet, err := ish.NewFleet([]ish.Subagent{worker}, ish.FleetOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	launch := func(prompt string) string {
		launched, err := fleet.Launch("worker", prompt)
		if err != nil || launched.Job == nil {
			t.Fatalf("launch %s: %v", prompt, err)
		}
		return launched.Job.JobID
	}
	a, b := launch("a"), launch("b")
	for _, prompt := range []string{"a", "b"} {
		select {
		case <-started[prompt]:
		case <-time.After(20 * time.Second):
			t.Fatalf("job %s never started", prompt)
		}
	}
	if _, err := fleet.Cancel(a); err != nil {
		t.Fatal(err)
	}
	if _, err := fleet.Drain(); err != nil {
		t.Fatal(err)
	}
	mu.Lock()
	defer mu.Unlock()
	if !woke["a"] || woke["b"] {
		t.Fatalf("cancelling job a woke the handlers %v", woke)
	}
	if !finished["a"] || !finished["b"] {
		t.Fatalf("Rust did not wait for the cancelled handler's answer: finished %v", finished)
	}
	if job, err := fleet.Get(a); err != nil || job == nil || job.Status != "cancelled" {
		t.Fatalf("job a: %+v %v", job, err)
	}
	if job, err := fleet.Get(b); err != nil || job == nil || job.Status != "completed" || job.Result == nil || *job.Result != "stopped b" {
		t.Fatalf("job b: %+v %v", job, err)
	}
}

// A cancelled drain leaves the jobs running. The core says when it runs the drain: it writes each operation it starts to the file
// ISH_ABI_TRACE_FILE names, which it reads once per process, so the test runs in a child process.
func TestACancelledDrainLeavesTheJobsRunning(t *testing.T) {
	command := exec.Command(os.Args[0], "-test.run=^TestCancelledDrainChild$", "-test.v")
	command.Env = append(os.Environ(), "ISH_TEST_DRAIN_CHILD=1", "ISH_ABI_TRACE_FILE="+filepath.Join(t.TempDir(), "abi.txt"))
	output, err := command.CombinedOutput()
	if err != nil || !strings.Contains(string(output), "--- PASS: TestCancelledDrainChild") {
		t.Fatalf("the child: %v\n%s", err, output)
	}
}

// A call sends what every SDK sends: the first pull of a stream names no event (`after` is not sent) and the next one the event handed out; the handle id
// of an object the caller gives is a member of the request, so a call that fixes no member has Rust layer nothing. The requests are read from the
// core's trace, which a process opens once, so a child process makes the calls.
func TestACallSendsTheRequestsEverySDKSends(t *testing.T) {
	trace := filepath.Join(t.TempDir(), "abi.txt")
	command := exec.Command(os.Args[0], "-test.run=^TestSentRequestsChild$", "-test.v")
	command.Env = append(os.Environ(), "ISH_TEST_SENT_REQUESTS_CHILD=1", "ISH_ABI_TRACE_FILE="+trace)
	output, err := command.CombinedOutput()
	if err != nil || !strings.Contains(string(output), "--- PASS: TestSentRequestsChild") {
		t.Fatalf("the child: %v\n%s", err, output)
	}
	written, err := os.ReadFile(trace)
	if err != nil {
		t.Fatal(err)
	}
	pulls := []string{}
	for line := range strings.Lines(string(written)) {
		if strings.HasPrefix(line, "agent.stream.advance\t") {
			pulls = append(pulls, line)
		}
	}
	if len(pulls) < 2 || strings.Contains(pulls[0], `"after"`) || !strings.Contains(pulls[1], `"after":`) {
		t.Fatalf("the pulls were sent %q", pulls)
	}
	if !strings.Contains(string(written), "eval.run.release\t{\"handle\":\"") {
		t.Fatalf("the release was not sent:\n%s", written)
	}
	if strings.Contains(string(written), `"layers":[null,{"run_id":"run-1"}`) {
		t.Fatalf("a call that fixes no member had its request layered:\n%s", written)
	}
}

// TestSentRequestsChild is the child's part of TestACallSendsTheRequestsEverySDKSends.
func TestSentRequestsChild(t *testing.T) {
	if os.Getenv("ISH_TEST_SENT_REQUESTS_CHILD") == "" {
		t.Skip("run by TestACallSendsTheRequestsEverySDKSends")
	}
	load(t)
	model := func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
		return types.ModelResponse{Content: new("done")}, nil
	}
	stream, err := ish.Agent{ModelHandler: model}.Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	for _, err := range stream.Events() {
		if err != nil {
			t.Fatal(err)
		}
	}
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer persistence.Close()
	if _, err := ish.Evaluation.ReleaseRunClaimWith("run-1", types.EvalRunReleaseRequest{Persistence: persistence}); err != nil {
		t.Fatal(err)
	}
}

// drainStarted is whether the core has started a fleet drain in this process.
func drainStarted() bool {
	trace, _ := os.ReadFile(os.Getenv("ISH_ABI_TRACE_FILE"))
	return strings.Contains(string(trace), "async_fleet.drain\t")
}

// TestCancelledDrainChild is the child's part of TestACancelledDrainLeavesTheJobsRunning: the call ends with stream_cancelled while the job's handler still works, and the job ends as if
// nobody had waited.
func TestCancelledDrainChild(t *testing.T) {
	if os.Getenv("ISH_TEST_DRAIN_CHILD") == "" {
		t.Skip("run by TestACancelledDrainLeavesTheJobsRunning")
	}
	load(t)
	started, release := make(chan struct{}), make(chan struct{})
	worker := ish.Subagent{Name: "worker", Description: "Waits.", Function: func(map[string]any, *ish.Cancellation) (any, error) {
		close(started)
		<-release
		return "finished", nil
	}}
	fleet, err := ish.NewFleet([]ish.Subagent{worker}, ish.FleetOptions{})
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	let := sync.OnceFunc(func() { close(release) })
	defer let()
	launched, err := fleet.Launch("worker", "go")
	if err != nil || launched.Job == nil {
		t.Fatalf("launch: %v", err)
	}
	select {
	case <-started:
	case <-time.After(20 * time.Second):
		t.Fatal("the job never started")
	}
	cancellation := must(ish.NewCancellation())
	drain := fleet.DrainWithAsync(types.AsyncFleetDrainRequest{TimeoutSeconds: new(60.0), Cancellation: cancellation})
	for deadline := time.Now().Add(20 * time.Second); !drainStarted(); time.Sleep(time.Millisecond) {
		if time.Now().After(deadline) {
			t.Fatal("the drain never started")
		}
	}
	cancellation.Cancel()
	if _, err := drain.Wait(); err == nil || codeOf(t, err) != "stream_cancelled" {
		t.Fatalf("a cancelled drain = %v", err)
	}
	if job, err := fleet.Get(launched.Job.JobID); err != nil || job == nil || job.Status != "running" {
		t.Fatalf("the job after the cancelled drain: %+v, %v", job, err)
	}
	let()
	if drained, err := fleet.DrainWith(types.AsyncFleetDrainRequest{TimeoutSeconds: new(60.0)}); err != nil || !drained.Idle {
		t.Fatalf("the second drain: %+v, %v", drained, err)
	}
	if job, err := fleet.Get(launched.Job.JobID); err != nil || job == nil || job.Status != "completed" || job.Result == nil || *job.Result != "finished" {
		t.Fatalf("the job: %+v, %v", job, err)
	}
}

// Leaving the loop over Events early closes the stream: its run ends and a later pull is Rust's stream_closed.
func TestLeavingTheEventsLoopEarlyClosesTheStream(t *testing.T) {
	stream, err := (ish.Agent{ModelHandler: streamingModel("a", "b", "c", "d")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	for range stream.Events() {
		break
	}
	if _, err := stream.Next(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("a pull after the loop was left early: %v", err)
	}
}

// A loop over a closed stream is refused as every other use of it is, and a loop over an ended one has nothing left.
func TestALoopOverAClosedStreamIsRefused(t *testing.T) {
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	for range stream.Events() {
	}
	for event, err := range stream.Events() {
		t.Fatalf("a loop over an ended stream yielded %v, %v", event, err)
	}
	if err := stream.Close(); err != nil {
		t.Fatal(err)
	}
	var failures []error
	for _, err := range stream.Events() {
		failures = append(failures, err)
	}
	if len(failures) != 1 || codeOf(t, failures[0]) != "stream_closed" {
		t.Fatalf("a loop over a closed stream yielded %v", failures)
	}
}

// An error from a pull is yielded by the loop once and closes the stream at once (not at collection), so the result is stream_closed; a stream
// left open would answer stream_not_finished. Rust fails every pull in a child process (ISH_ABI_FAULT_INJECT is read once per process).
func TestAnErrorFromAPullInTheLoopClosesTheStream(t *testing.T) {
	command := exec.Command(os.Args[0], "-test.run=^TestPullFaultChild$", "-test.v")
	hooked := os.Getenv("ISH_TEST_HOOK_LIBRARY")
	if hooked == "" {
		t.Fatal("ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote.")
	}
	command.Env = append(os.Environ(), "ISH_TEST_PULL_FAULT_CHILD=1", "ISH_NATIVE_LIBRARY="+hooked, "ISH_ABI_FAULT_INJECT=agent.stream.advance")
	output, err := command.CombinedOutput()
	if err != nil || !strings.Contains(string(output), "--- PASS: TestPullFaultChild") {
		t.Fatalf("the child: %v\n%s", err, output)
	}
}

// TestPullFaultChild is the child's part of TestAnErrorFromAPullInTheLoopClosesTheStream.
func TestPullFaultChild(t *testing.T) {
	if os.Getenv("ISH_TEST_PULL_FAULT_CHILD") == "" {
		t.Skip("run by TestAnErrorFromAPullInTheLoopClosesTheStream")
	}
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	var failures []error
	for _, err := range stream.Events() {
		if err != nil {
			failures = append(failures, err)
		}
	}
	if len(failures) != 1 {
		t.Fatalf("the loop yielded %d errors: %v", len(failures), failures)
	}
	if _, err := stream.Result(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("the result after the loop failed: %v", err)
	}
}

// A loop's pull names its handle, so Rust itself closes the stream of a failed one: no Close of the SDK is made here.
func TestAFailedLoopPullIsClosedByRust(t *testing.T) {
	command := exec.Command(os.Args[0], "-test.run=^TestLoopPullFaultChild$", "-test.v")
	hooked := os.Getenv("ISH_TEST_HOOK_LIBRARY")
	if hooked == "" {
		t.Fatal("ISH_TEST_HOOK_LIBRARY is not set")
	}
	command.Env = append(os.Environ(), "ISH_TEST_LOOP_PULL_FAULT_CHILD=1", "ISH_NATIVE_LIBRARY="+hooked, "ISH_ABI_FAULT_INJECT=agent.stream.advance")
	output, err := command.CombinedOutput()
	if err != nil || !strings.Contains(string(output), "--- PASS: TestLoopPullFaultChild") {
		t.Fatalf("the child: %v\n%s", err, output)
	}
}

// TestLoopPullFaultChild is the child's part of TestAFailedLoopPullIsClosedByRust.
func TestLoopPullFaultChild(t *testing.T) {
	if os.Getenv("ISH_TEST_LOOP_PULL_FAULT_CHILD") == "" {
		t.Skip("run by TestAFailedLoopPullIsClosedByRust")
	}
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	pulls := *(**core.Pulls)(reflect.ValueOf(stream).Elem().FieldByName("pulls").Addr().UnsafePointer())
	// the close Rust makes succeeds here, so the failure carries no cause
	if event, err := core.NextEvent[types.StreamEvent](pulls, pulls.Loop(), nil, false); event != nil || err == nil || errors.Unwrap(err) != nil {
		t.Fatalf("a failed pull: %v, %v", event, err)
	}
	if _, err := stream.Result(); codeOf(t, err) != "stream_closed" {
		t.Fatalf("the result after a failed loop pull: %v", err)
	}
}

// A loop's pull whose close fails too carries the close's failure as its cause, as in every SDK.
func TestAFailedLoopPullCarriesTheClosesFailure(t *testing.T) {
	stream, err := (ish.Agent{ModelHandler: streamingModel("a")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	pulls := *(**core.Pulls)(reflect.ValueOf(stream).Elem().FieldByName("pulls").Addr().UnsafePointer())
	// an operation Rust does not have, and a cell nobody holds: the pull fails, and so does the close of it
	*(*string)(reflect.ValueOf(pulls).Elem().FieldByName("operation").Addr().UnsafePointer()) = "no.such.operation"
	turn, nobody := pulls.Loop(), uint64(1)<<52
	*(**uint64)(reflect.ValueOf(&turn).Elem().FieldByName("cell").Addr().UnsafePointer()) = &nobody
	_, err = core.NextEvent[types.StreamEvent](pulls, turn, nil, false)
	if cause := errors.Unwrap(err); cause == nil || !strings.Contains(cause.Error(), "unknown handle cell") || codeOf(t, err) != "invalid_argument" {
		t.Fatalf("the failure of the pull: %v, cause %v", err, cause)
	}
}

// A stream read to its end is not closed by the loop: its result is still there.
func TestAStreamReadToItsEndKeepsItsResult(t *testing.T) {
	stream, err := (ish.Agent{ModelHandler: streamingModel("a", "b")}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	for _, err := range stream.Events() {
		if err != nil {
			t.Fatal(err)
		}
	}
	if response, err := stream.Result(); err != nil || response.Content != "done" {
		t.Fatalf("result = %v, %v", response, err)
	}
}

// A NUL byte cannot cross the C string ABI: a streamed chunk that holds one is refused with nul_byte, never truncated.
func TestAStreamedChunkWithANulByteIsRefused(t *testing.T) {
	refusal := make(chan error, 1)
	model := func(_ types.HostModelRequest, sink *ish.ModelChunks) (types.ModelResponse, error) {
		refusal <- sink.Send("before\x00after")
		return types.ModelResponse{Content: new("done")}, nil
	}
	stream, err := (ish.Agent{ModelHandler: model}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	for range stream.Events() {
	}
	select {
	case err := <-refusal:
		if codeOf(t, err) != "nul_byte" {
			t.Fatalf("code %v", err)
		}
	case <-time.After(20 * time.Second):
		t.Fatal("the model handler was never called")
	}
}

// A connector's close function that panics does not end the process: close reports it.
func TestAPanickingConnectorCloseFunctionDoesNotEndTheProcess(t *testing.T) {
	load(t)
	closing := make(chan struct{}, 1)
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{
		Storage: func(types.StorageRequest) (any, error) { return nil, nil },
		StorageClose: func() error {
			closing <- struct{}{}
			panic("close failed")
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := persistence.Close(); err == nil || !strings.Contains(err.Error(), "close failed") {
		t.Fatalf("close answered %v", err)
	}
	if len(closing) != 1 {
		t.Fatal("the close function was never called")
	}
	if err := persistence.Close(); err != nil {
		t.Fatal(err)
	}
}

// fleetOpen is whether Rust still serves the fleet handle (asked by id).
func fleetOpen(id string) bool {
	_, err := core.Call[any]("async_fleet.list", map[string]any{"handle": id})
	return err == nil
}

// launchOnTemporaryFleet starts a job whose handler blocks until release is closed and returns the fleet's handle id: the fleet is a temporary.
//
//go:noinline
func launchOnTemporaryFleet(t *testing.T, started chan<- struct{}, release <-chan struct{}) (string, weak.Pointer[ish.Fleet]) {
	t.Helper()
	worker := ish.Subagent{Name: "worker", Description: "Blocks until released.", Function: func(map[string]any, *ish.Cancellation) (any, error) {
		started <- struct{}{}
		<-release
		return "done", nil
	}}
	fleet, err := ish.NewFleet([]ish.Subagent{worker}, ish.FleetOptions{})
	if err != nil {
		t.Fatal(err)
	}
	id, err := core.HandleOf(fleet)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := fleet.Launch("worker", "p"); err != nil {
		t.Fatal(err)
	}
	return id, weak.Make(fleet)
}

// The cleanup of a collected fleet whose handler is still running returns at once (`handle.release` closes the fleet without waiting for its
// handlers): the fleet is gone while the handler still blocks.
func TestTheCleanupOfACollectedFleetDoesNotWaitForItsRunningHandler(t *testing.T) {
	load(t)
	started, release := make(chan struct{}, 1), make(chan struct{})
	defer close(release)
	id, fleet := launchOnTemporaryFleet(t, started, release)
	select {
	case <-started:
	case <-time.After(20 * time.Second):
		t.Fatal("the job never started")
	}
	// Well under the 10 s a close waits for a cancelled handler (CANCELLED_CALL_GRACE): a close from the cleanup would still be waiting.
	requireCollected(t, "the fleet", fleet)
	for deadline := time.Now().Add(5 * time.Second); fleetOpen(id); {
		if time.Now().After(deadline) {
			t.Fatal("the collected fleet stayed open while its handler ran: its cleanup waited for the handler")
		}
		collect()
	}
}

// keepChunks is a host model that keeps its chunk sink past the end of its request.
func keepChunks(kept **ish.ModelChunks) func(types.HostModelRequest, *ish.ModelChunks) (types.ModelResponse, error) {
	return func(_ types.HostModelRequest, sink *ish.ModelChunks) (types.ModelResponse, error) {
		*kept = sink
		return types.ModelResponse{Content: new("done")}, nil
	}
}

// A chunk Rust refuses is raised as chunk_refused (Rust names the reason): here a chunk sent after the run ended.
func TestAChunkSentAfterTheRunEndedIsRefused(t *testing.T) {
	var kept *ish.ModelChunks
	stream, err := (ish.Agent{ModelHandler: keepChunks(&kept)}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	for range stream.Events() {
	}
	_ = stream.Close()
	err = kept.Send("late")
	if codeOf(t, err) != "chunk_refused" {
		t.Fatalf("a chunk after the run ended: %v", err)
	}
}

// A chunk that is not UTF-8 is refused by Rust (invalid_text), not dropped.
func TestAChunkThatIsNotUTF8IsRefused(t *testing.T) {
	refusal := make(chan error, 1)
	model := func(_ types.HostModelRequest, sink *ish.ModelChunks) (types.ModelResponse, error) {
		refusal <- sink.Send("bad \xff text")
		return types.ModelResponse{Content: new("done")}, nil
	}
	stream, err := (ish.Agent{ModelHandler: model}).Stream("x")
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	for range stream.Events() {
	}
	err = <-refusal
	if codeOf(t, err) != "chunk_refused" || !strings.Contains(err.Error(), "invalid_text") {
		t.Fatalf("a chunk that is not UTF-8: %v", err)
	}
}
