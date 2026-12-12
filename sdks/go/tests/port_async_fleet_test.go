package tests

import (
	"context"
	"strings"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Re-port of sdks/go TestAsyncDelegationFleetUsesRustToolsAndSchedulesHostCallback. The old AsyncDelegationFleet class
// turned Rust's tool descriptors (async_job.tool_definitions) into host-executed tools, ran each through
// async_jobs.tool_action and scheduled the host callback when Rust answered "launch". It was blocked because the
// generated SDK could not run host-executed tools through agent.run. It can now: this test builds the same tools with
// the SDK's AgentTool adapter and drives them with a real agent run. The class itself (store lifetime, cancellation,
// Close) is Gen/R3 work; see the ledger.
func TestPortAsyncDelegationFleetToolsRunThroughAgentRun(t *testing.T) {
	c := open(t)
	handle := ptAsyncJobs(t, c, "")
	t.Cleanup(func() { _, _ = c.HandleClose(ish.HandleCloseRequest{Handle: handle}) })
	if _, err := c.AsyncJobFormat(ish.AsyncJobFormatRequest{Action: "validate_name", SubagentName: ptr("worker")}); err != nil {
		t.Fatal(err)
	}
	defs, err := c.AsyncJobToolDefinitions(ish.AsyncJobToolDefinitionsRequest{})
	if err != nil {
		t.Fatal(err)
	}
	if len(defs.Tools) != 6 || defs.Tools[0]["parameters"] == nil {
		t.Fatalf("expected six Rust-defined tools with schemas, got %#v", defs.Tools)
	}
	called := make(chan string, 1)
	var tools []ish.AgentTool
	for _, d := range defs.Tools {
		name, _ := d["name"].(string)
		desc, _ := d["description"].(string)
		params, _ := d["parameters"].(map[string]any)
		tools = append(tools, ish.AgentTool{
			Descriptor: ish.AgentRunRequestToolsItem{Name: name, Description: &desc, Parameters: params},
			Execute: func(_ context.Context, args map[string]any) (any, error) {
				res, err := c.AsyncJobsToolAction(ish.AsyncJobsToolActionRequest{
					Handle: handle, ToolName: ish.AsyncJobsToolActionRequestToolName(name), Arguments: args, Subagents: []string{"worker"}})
				if err != nil {
					return nil, err
				}
				if res.Action == "launch" {
					prompt, _ := res.Job["prompt"].(string)
					called <- prompt
				}
				return res.Text, nil
			},
		})
	}
	var launchReply string
	turn := 0
	res, err := c.Run(context.Background(), ish.AgentRequest{
		Tools: tools,
		Model: func(_ context.Context, r map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("1", "launch_subagent", map[string]any{"subagent_name": "worker", "prompt": "inspect this"})), nil
			}
			launchReply = toolMessages(r)["launch_subagent"]
			return modelReply("launched"), nil
		},
	})
	if err != nil || res.Content != "launched" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
	if !strings.Contains(launchReply, "launched in background") {
		t.Fatalf("launch did not use Rust's result text: %q", launchReply)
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
