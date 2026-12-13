package tests

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Port of sdks/go TestAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback, plus tests for the Rust-owned fleet.
// The agent HTTP server tests are in http_server_test.go.

func waitStatus(t *testing.T, f *ish.AsyncDelegationFleet, id, want string) *ish.AsyncJob {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		job, err := f.Get(id)
		if err != nil {
			t.Fatal(err)
		}
		if job != nil && job.Status == want {
			return job
		}
		time.Sleep(10 * time.Millisecond)
	}
	job, _ := f.Get(id)
	t.Fatalf("job %s never reached %s: %+v", id, want, job)
	return nil
}

func TestPortAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback(t *testing.T) {
	open(t)
	called := make(chan string, 1)
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"worker": ish.SubagentFunc(func(_ context.Context, prompt string) (string, error) { called <- prompt; return "finished", nil }),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	tools, err := fleet.GetTools()
	if err != nil {
		t.Fatal(err)
	}
	if len(tools) != 6 || tools[0].Parameters == nil {
		t.Fatalf("expected six Rust-defined tools with schemas, got %#v", tools)
	}
	var launch ish.Tool
	for _, tool := range tools {
		if tool.Name == "launch_subagent" {
			launch = tool
		}
	}
	// The descriptor is Rust's own, untouched: agent.run executes its operation inside Rust, the host adds no executor.
	if launch.Execute != nil || launch.Operation == nil || *launch.Operation != "async_fleet.tool_action" ||
		launch.BasePayload["handle"] != fleet.Handle || launch.ResultTextField == nil {
		t.Fatalf("fleet tool was re-wrapped by the host: %+v", launch)
	}
	if _, err := fleet.Launch("worker", "inspect this"); err != nil {
		t.Fatal(err)
	}
	select {
	case prompt := <-called:
		if prompt != "inspect this" {
			t.Fatalf("callback prompt = %q", prompt)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("host callback was not scheduled")
	}
}

func TestFleetToolsRunThroughAgentRun(t *testing.T) {
	c := open(t)
	called := make(chan string, 1)
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"worker": ish.SubagentFunc(func(_ context.Context, prompt string) (string, error) { called <- prompt; return "ok", nil }),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	tools, err := fleet.GetTools()
	if err != nil {
		t.Fatal(err)
	}
	turn, launchReply := 0, ""
	res, err := c.Run(context.Background(), ish.AgentRequest{
		Tools: tools,
		ModelProvider: mapModel(func(_ context.Context, r map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("1", "launch_subagent", map[string]any{"subagent_name": "worker", "prompt": "go"})), nil
			}
			launchReply = toolMessages(r)["launch_subagent"]
			return modelReply("launched"), nil
		}),
	})
	if err != nil || res.Content != "launched" || !strings.Contains(launchReply, "launched in background") {
		t.Fatalf("res=%+v reply=%q err=%v", res, launchReply, err)
	}
	if prompt := <-called; prompt != "go" {
		t.Fatalf("prompt = %q", prompt)
	}
}

func TestFleetLaunchCompletesListsAndDrains(t *testing.T) {
	open(t)
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"worker": ish.SubagentFunc(func(_ context.Context, prompt string) (string, error) { return "echo:" + prompt, nil }),
		"broken": ish.SubagentFunc(func(context.Context, string) (string, error) { return "", errors.New("boom") }),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	ok, err := fleet.Launch("worker", "hello")
	if err != nil {
		t.Fatal(err)
	}
	bad, err := fleet.Launch("broken", "x")
	if err != nil {
		t.Fatal(err)
	}
	drained, err := fleet.Drain(ptr(5.0))
	if err != nil || !drained.Idle || drained.Running != 0 {
		t.Fatalf("drain = %+v err=%v", drained, err)
	}
	job := waitStatus(t, fleet, ok.Job.JobId, "completed")
	if job.Result == nil || *job.Result != "echo:hello" {
		t.Fatalf("job = %+v", job)
	}
	failed := waitStatus(t, fleet, bad.Job.JobId, "failed")
	if failed.Error == nil || !strings.Contains(*failed.Error, "boom") {
		t.Fatalf("failed = %+v", failed)
	}
	jobs, err := fleet.List()
	if err != nil || len(jobs) != 2 {
		t.Fatalf("jobs = %+v err=%v", jobs, err)
	}
	if missing, err := fleet.Get("nope"); err != nil || missing != nil {
		t.Fatalf("missing = %+v err=%v", missing, err)
	}
	if _, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{" ": ish.SubagentFunc(func(context.Context, string) (string, error) { return "", nil })}, "", nil, nil); err == nil {
		t.Fatal("blank subagent name must be rejected by Rust")
	}
}

func TestFleetCancelStopsTheHandlerContext(t *testing.T) {
	open(t)
	started := make(chan struct{})
	stopped := make(chan struct{})
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"slow": ish.SubagentFunc(func(ctx context.Context, _ string) (string, error) {
			close(started)
			<-ctx.Done()
			close(stopped)
			return "", ctx.Err()
		}),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	launched, err := fleet.Launch("slow", "p")
	if err != nil {
		t.Fatal(err)
	}
	<-started
	if _, err := fleet.Cancel(launched.Job.JobId); err != nil {
		t.Fatal(err)
	}
	select {
	case <-stopped:
	case <-time.After(5 * time.Second):
		t.Fatal("handler context was not cancelled")
	}
	waitStatus(t, fleet, launched.Job.JobId, "cancelled")
}

func TestFleetCloseCancelsRunningJobsAndWaits(t *testing.T) {
	open(t)
	started := make(chan struct{})
	finished := make(chan struct{})
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"slow": ish.SubagentFunc(func(ctx context.Context, _ string) (string, error) {
			close(started)
			<-ctx.Done()
			close(finished)
			return "", ctx.Err()
		}),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := fleet.Launch("slow", "p"); err != nil {
		t.Fatal(err)
	}
	<-started
	if err := fleet.Close(); err != nil {
		t.Fatal(err)
	}
	select {
	case <-finished:
	default:
		t.Fatal("Close returned before the handler finished")
	}
	if err := fleet.Close(); err != nil {
		t.Fatalf("second Close: %v", err)
	}
	if _, err := fleet.Launch("slow", "p"); err == nil {
		t.Fatal("a closed fleet must reject launches")
	}
}

func TestAsyncFleetRegisterSubagentAddsANameToTheRunningRustFleet(t *testing.T) {
	c := open(t)
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"worker": ish.SubagentFunc(func(_ context.Context, prompt string) (string, error) { return prompt, nil }),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	added, err := c.AsyncFleetRegisterSubagent(ish.AsyncFleetRegisterSubagentRequest{Handle: fleet.Handle, Name: "late"})
	if err != nil || !added.Registered || strings.Join(added.Subagents, ",") != "worker,late" {
		t.Fatalf("register: %+v err=%v", added, err)
	}
	again, err := c.AsyncFleetRegisterSubagent(ish.AsyncFleetRegisterSubagentRequest{Handle: fleet.Handle, Name: "late"})
	if err != nil || again.Registered {
		t.Fatalf("a second registration must report registered=false: %+v err=%v", again, err)
	}
	if _, err := c.AsyncFleetRegisterSubagent(ish.AsyncFleetRegisterSubagentRequest{Handle: fleet.Handle, Name: " "}); err == nil {
		t.Fatal("Rust must refuse a blank subagent name")
	}
}

// RegisterSubagent (0.1.2) adds a subagent to a running fleet; a second registration replaces the handler, Rust rejects a
// blank name and the fleet keeps serving the others.
func TestFleetRegisterSubagentAddsToARunningFleet(t *testing.T) {
	open(t)
	fleet, err := ish.NewAsyncDelegationFleet(map[string]ish.AsyncSubagentHandler{
		"worker": ish.SubagentFunc(func(_ context.Context, prompt string) (string, error) { return "echo:" + prompt, nil }),
	}, "", nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer fleet.Close()
	if _, err := fleet.Launch("late", "x"); err == nil {
		t.Fatal("an unregistered subagent must be refused")
	}
	if err := fleet.RegisterSubagent("late", ish.SubagentFunc(func(_ context.Context, prompt string) (string, error) { return "v1:" + prompt, nil })); err != nil {
		t.Fatal(err)
	}
	first, err := fleet.Launch("late", "a")
	if err != nil {
		t.Fatal(err)
	}
	if job := waitStatus(t, fleet, first.Job.JobId, "completed"); job.Result == nil || *job.Result != "v1:a" {
		t.Fatalf("job = %+v", job)
	}
	if err := fleet.RegisterSubagent("late", ish.SubagentFunc(func(_ context.Context, prompt string) (string, error) { return "v2:" + prompt, nil })); err != nil {
		t.Fatal(err)
	}
	second, err := fleet.Launch("late", "b")
	if err != nil {
		t.Fatal(err)
	}
	if job := waitStatus(t, fleet, second.Job.JobId, "completed"); job.Result == nil || *job.Result != "v2:b" {
		t.Fatalf("a second registration replaces the handler: %+v", job)
	}
	if err := fleet.RegisterSubagent(" ", ish.SubagentFunc(func(context.Context, string) (string, error) { return "", nil })); err == nil || !strings.Contains(err.Error(), "blank") {
		t.Fatalf("Rust must reject a blank name: %v", err)
	}
	if err := fleet.RegisterSubagent("x", nil); err == nil {
		t.Fatal("a nil handler must be rejected")
	}
	ok, err := fleet.Launch("worker", "still")
	if err != nil {
		t.Fatal(err)
	}
	if job := waitStatus(t, fleet, ok.Job.JobId, "completed"); job.Result == nil || *job.Result != "echo:still" {
		t.Fatalf("job = %+v", job)
	}
	if err := fleet.Close(); err != nil {
		t.Fatal(err)
	}
	if err := fleet.RegisterSubagent("after", ish.SubagentFunc(func(context.Context, string) (string, error) { return "", nil })); err == nil {
		t.Fatal("a closed fleet must refuse a registration")
	}
}
