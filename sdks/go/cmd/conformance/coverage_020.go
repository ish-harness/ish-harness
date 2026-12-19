package main

import (
	"encoding/hex"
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
	makeAgent := func(name string, record bool) (ish.Agent, *ish.Persistence) {
		p := &ish.Persistence{Path: filepath.Join(dir, name+".db")}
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
						content := ""
						if m.Content != nil {
							content = *m.Content
						}
						messages = append(messages, m.Role+":"+content)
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
		return a, p
	}
	a, p := makeAgent("first", true)
	defer p.Close()
	options.ResumeCheckpoint = false
	result, err := a.RunWith(simplePrompt(tc), options)
	if err != nil {
		return nil, err
	}
	b, q := makeAgent("second", false)
	defer q.Close()
	options.ResumeCheckpoint = true
	_, resumeErr := b.RunWith(simplePrompt(tc), options)
	return map[string]any{"content": result.Content, "tool_calls": len(calls), "tool_arguments": calls, "provider_messages": seen, "trace_id": result.TraceID,
		"resume_without_checkpoint_rejected": resumeErr != nil && strings.Contains(resumeErr.Error(), "has no checkpoint to resume")}, nil
}

func fleetCoverage(_ *IshClient, tc map[string]any) (map[string]any, error) {
	run := func(async bool) (map[string]any, error) {
		fleet := &ish.Fleet{Subagents: []ish.Subagent{{Name: "researcher", Description: "Researches a topic.", Function: func(args map[string]any, _ *ish.Cancellation) (any, error) {
			return "Notes on " + asString(args["prompt"]), nil
		}}}}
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
	sandbox := &ish.Sandbox{}
	defer sandbox.Close()
	profile := any(map[string]any{"required_isolation": "runtime", "limits": map[string]any{"wall_time_ms": 1000, "memory_bytes": 131072, "output_bytes": 64}})
	result, err := sandbox.RunWasiModuleWith(module, types.SandboxWasmExecuteRequest{Profile: &profile, FuelLimit: new(100000)})
	if err != nil {
		return nil, err
	}
	return map[string]any{"exit_code": result.ExitCode, "timed_out": result.TimedOut, "output_truncated": result.OutputTruncated, "stdout_hex": hex.EncodeToString(result.Stdout), "stderr_hex": hex.EncodeToString(result.Stderr)}, nil
}
