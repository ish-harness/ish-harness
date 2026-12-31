package main

import (
	"encoding/hex"
	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"os"
	"path/filepath"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func runOptionsCoverage(_ *IshClient, tc map[string]any) (map[string]any, error) {
	options, err := viaJSON[types.AgentRunRequest](tc["run_options"])
	if err != nil {
		return nil, err
	}
	dir, err := os.MkdirTemp("", "ish-run-options-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(dir)
	seen := []string{}
	calls := []string{}
	makeAgent := func(name string, record bool) (ish.Agent, *ish.Persistence, error) {
		p, err := ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(dir, name+".db")})
		if err != nil {
			return ish.Agent{}, nil, err
		}
		a := ish.Agent{Name: new("assistant"), Persistence: p,
			Tools: []ish.Tool{{Name: "echo", Description: "Execute an approved action.", Parameters: "value: string", RequiresApproval: true,
				Function: func(args map[string]any, _ *ish.Cancellation) (any, error) {
					value := asString(args["value"])
					if record {
						calls = append(calls, value)
					}
					return value, nil
				}}},
			ModelHandler: func(req types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
				answered := false
				messages := []string{}
				for _, m := range req.Messages {
					if m.Role == "tool" {
						answered = true
					}
					if m.Role != "system" && m.Role != "tool" && len(seen) == 0 {
						messages = append(messages, m.Role+":"+messageText(m))
					}
				}
				if record && len(seen) == 0 {
					seen = append(seen, messages...)
				}
				if answered {
					return types.ModelResponse{Content: new("done")}, nil
				}
				return types.ModelResponse{ToolCalls: new([]types.ToolCall{{ID: "call-1", Name: "echo", Arguments: map[string]any{"value": "approved"}}})}, nil
			},
		}
		return a, p, nil
	}
	a, p, err := makeAgent("first", true)
	if err != nil {
		return nil, err
	}
	defer p.Close()
	options.ResumeCheckpoint = false
	result, err := a.RunWith(simplePrompt(tc), options)
	if err != nil {
		return nil, err
	}
	b, q, err := makeAgent("second", false)
	if err != nil {
		return nil, err
	}
	defer q.Close()
	options.ResumeCheckpoint = true
	_, resumeErr := b.RunWith(simplePrompt(tc), options)
	return map[string]any{"content": result.Content, "tool_calls": len(calls), "tool_arguments": calls, "provider_messages": seen, "trace_id": result.TraceID,
		"resume_without_checkpoint_rejected": resumeErr != nil && strings.Contains(resumeErr.Error(), "has no checkpoint to resume")}, nil
}

func fleetCoverage(_ *IshClient, tc map[string]any) (map[string]any, error) {
	run := func(async bool) (map[string]any, error) {
		fleet, err := ish.NewFleet([]ish.Subagent{{Name: "researcher", Description: "Researches a topic.", Function: func(args map[string]any, _ *ish.Cancellation) (any, error) {
			return "Notes on " + asString(args["prompt"]), nil
		}}}, ish.FleetOptions{})
		if err != nil {
			return nil, err
		}
		defer fleet.Close()
		if async {
			if _, err := fleet.LaunchAsync("researcher", simplePrompt(tc)).Wait(); err != nil {
				return nil, err
			}
			drained, err := fleet.DrainAsync().Wait()
			if err != nil {
				return nil, err
			}
			jobs, err := fleet.ListAsync().Wait()
			if err != nil {
				return nil, err
			}
			return fleetForm(drained, jobs), nil
		}
		if _, err := fleet.Launch("researcher", simplePrompt(tc)); err != nil {
			return nil, err
		}
		drained, err := fleet.Drain()
		if err != nil {
			return nil, err
		}
		jobs, err := fleet.List()
		if err != nil {
			return nil, err
		}
		return fleetForm(drained, jobs), nil
	}
	b, err := run(false)
	if err != nil {
		return nil, err
	}
	a, err := run(true)
	if err != nil {
		return nil, err
	}
	return map[string]any{"blocking": b, "asynchronous": a}, nil
}

func fleetForm(d types.AsyncFleetDrainResponse, jobs []types.AsyncJob) map[string]any {
	statuses := []string{}
	results := []any{}
	for _, j := range jobs {
		statuses = append(statuses, j.Status)
		results = append(results, j.Result)
	}
	return map[string]any{"idle": d.Idle, "running": d.Running, "statuses": statuses, "results": results}
}

func wasiBytesCoverage(_ *IshClient, tc map[string]any) (map[string]any, error) {
	module, err := hex.DecodeString(asString(tc["module_hex"]))
	if err != nil {
		return nil, err
	}
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{})
	if err != nil {
		return nil, err
	}
	defer sandbox.Close()
	profile := any(map[string]any{"required_isolation": "runtime", "limits": map[string]any{"wall_time_ms": 1000, "memory_bytes": 131072, "output_bytes": 64}})
	result, err := sandbox.RunWasiModuleWith(module, types.SandboxWasmExecuteRequest{Profile: &profile, FuelLimit: new(100000)})
	if err != nil {
		return nil, err
	}
	return map[string]any{"exit_code": result.ExitCode, "timed_out": result.TimedOut, "output_truncated": result.OutputTruncated, "stdout_hex": hex.EncodeToString(result.Stdout), "stderr_hex": hex.EncodeToString(result.Stderr)}, nil
}

// agentRunHostOverrides: a host member (`tools`) given to one run replaces the agent's for that run only; the next run is the
// agent's again.
// agentRunHostMembersMerge: a run that gives only some host members is served exactly the members Rust chose, member by member: the run's own where
// it gave one, the agent's for every other member.
func agentRunHostMembersMerge(tc map[string]any) (map[string]any, error) {
	offered := [][]string{}
	called := []string{}
	events := map[string]int{"agent": 0, "run": 0}
	toolNamed := func(name string) ish.Tool {
		return ish.Tool{Name: name, Description: "The " + name + " tool.", Parameters: "value: string",
			Function: func(map[string]any, *ish.Cancellation) (any, error) {
				called = append(called, name)
				return name, nil
			}}
	}
	listener := func(source string) func(types.StreamEvent) error {
		return func(types.StreamEvent) error {
			events[source]++
			return nil
		}
	}
	observed := func(response types.AgentRunResponse, err error) (map[string]any, error) {
		if err != nil {
			return nil, err
		}
		seen := map[string]any{"content": response.Content, "tools_offered": offered, "tools_called": called,
			"agent_events_seen": events["agent"] > 0, "run_events_seen": events["run"] > 0}
		offered, called = [][]string{}, []string{}
		events["agent"], events["run"] = 0, 0
		return seen, nil
	}
	agent := ish.Agent{Name: new("assistant"), Tools: []ish.Tool{toolNamed("agent_tool")}, OnEvent: listener("agent"),
		ModelHandler: func(req types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
			names := []string{}
			for _, item := range req.Tools {
				names = append(names, simpleToolName(a_json(item)))
			}
			offered = append(offered, names)
			answered := false
			for _, m := range req.Messages {
				if m.Role == "tool" {
					answered = true
				}
			}
			if answered || len(names) == 0 {
				return types.ModelResponse{Content: new("done")}, nil
			}
			return types.ModelResponse{ToolCalls: new([]types.ToolCall{{ID: "call-1", Name: names[0], Arguments: map[string]any{"value": "x"}}})}, nil
		}}
	toolsOnly, err := observed(agent.RunWith(simplePrompt(tc), types.AgentRunRequest{Tools: []ish.Tool{toolNamed("run_tool")}}))
	if err != nil {
		return nil, err
	}
	eventsOnly, err := observed(agent.RunWith(simplePrompt(tc), types.AgentRunRequest{OnEvent: listener("run")}))
	if err != nil {
		return nil, err
	}
	return map[string]any{"tools_only": toolsOnly, "events_only": eventsOnly}, nil
}

func agentRunHostOverrides(_ *IshClient, tc map[string]any) (map[string]any, error) {
	if tc["scenario"] == "members_merge" {
		return agentRunHostMembersMerge(tc)
	}
	offered := [][]string{}
	called := []string{}
	toolNamed := func(name string) ish.Tool {
		return ish.Tool{Name: name, Description: "The " + name + " tool.", Parameters: "value: string",
			Function: func(map[string]any, *ish.Cancellation) (any, error) {
				called = append(called, name)
				return name, nil
			}}
	}
	agent := ish.Agent{Name: new("assistant"), Tools: []ish.Tool{toolNamed("agent_tool")},
		ModelHandler: func(req types.HostModelRequest, _ *ish.ModelChunks) (types.ModelResponse, error) {
			names := []string{}
			for _, item := range req.Tools {
				names = append(names, simpleToolName(a_json(item)))
			}
			offered = append(offered, names)
			answered := false
			for _, m := range req.Messages {
				if m.Role == "tool" {
					answered = true
				}
			}
			if answered || len(names) == 0 {
				return types.ModelResponse{Content: new("done")}, nil
			}
			return types.ModelResponse{ToolCalls: new([]types.ToolCall{{ID: "call-1", Name: names[0], Arguments: map[string]any{"value": "x"}}})}, nil
		}}
	over, err := agent.RunWith(simplePrompt(tc), types.AgentRunRequest{Tools: []ish.Tool{toolNamed("run_tool")}})
	if err != nil {
		return nil, err
	}
	overOffered, overCalled := offered, called
	offered, called = [][]string{}, []string{}
	plain, err := agent.Run(simplePrompt(tc))
	if err != nil {
		return nil, err
	}
	return map[string]any{"content": over.Content, "tools_offered": overOffered, "tools_called": overCalled,
		"next_run": map[string]any{"content": plain.Content, "tools_offered": offered, "tools_called": called}}, nil
}

// fleetRegisteredOrder: a Fleet registers its subagents in the caller's order: the names Rust keeps, read after one more is registered.
func fleetRegisteredOrder(client *IshClient, _ map[string]any) (map[string]any, error) {
	subagents := []ish.Subagent{}
	for _, name := range []string{"zeta", "alpha", "mid"} {
		subagents = append(subagents, ish.Subagent{Name: name, Description: "The " + name + " subagent.",
			Function: func(map[string]any, *ish.Cancellation) (any, error) { return "done", nil }})
	}
	fleet, err := ish.NewFleet(subagents, ish.FleetOptions{DbPath: "", SqliteSynchronous: ""})
	if err != nil {
		return nil, err
	}
	defer fleet.Close()
	handle, err := core.HandleOf(fleet)
	if err != nil {
		return nil, err
	}
	registered, err := client.Invoke("async_fleet.register_subagent", map[string]any{"handle": handle, "name": "extra"})
	if err != nil {
		return nil, err
	}
	return map[string]any{"subagents": registered["subagents"], "registered": registered["registered"]}, nil
}
