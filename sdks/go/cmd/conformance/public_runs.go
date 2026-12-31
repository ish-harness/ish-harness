package main

// public_runs.go: the `public_runs` case kind. Each entry of `runs` is one call of the public surface over a workspace of
// its own; the answer is reduced to the members the case names. Mirrors `public_runs` of the Python runner.

import (
	"encoding/base64"
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// publicSubstitute replaces `$workspace`, `$mock` and `$mcp_server` (the command line of the fixture server) in every
// string of value.
func publicSubstitute(value any, replacer *strings.Replacer) any {
	switch typed := value.(type) {
	case string:
		return replacer.Replace(typed)
	case []any:
		out := make([]any, len(typed))
		for i, item := range typed {
			out[i] = publicSubstitute(item, replacer)
		}
		return out
	case map[string]any:
		out := make(map[string]any, len(typed))
		for k, item := range typed {
			out[k] = publicSubstitute(item, replacer)
		}
		return out
	}
	return value
}

// publicMember is the member at a dotted path; a step that is a number is an index, `*` is the whole value. A missing
// member is null.
func publicMember(value any, path string) any {
	if path == "*" {
		return value
	}
	for step := range strings.SplitSeq(path, ".") {
		if items, ok := value.([]any); ok {
			index, err := strconv.Atoi(step)
			if err != nil || index >= len(items) {
				return nil
			}
			value = items[index]
			continue
		}
		value = asMap(value)[step]
	}
	return value
}

// publicWorkspace writes the entry's `files` (text) and `binary_files` (base64) into root.
func publicWorkspace(entry map[string]any, root string) error {
	if err := os.MkdirAll(root, 0o755); err != nil {
		return err
	}
	for name, text := range asMap(entry["files"]) {
		if err := os.WriteFile(filepath.Join(root, name), []byte(asString(text)), 0o644); err != nil {
			return err
		}
	}
	for name, text := range asMap(entry["binary_files"]) {
		data, err := base64.StdEncoding.DecodeString(asString(text))
		if err != nil {
			return err
		}
		if err := os.WriteFile(filepath.Join(root, name), data, 0o644); err != nil {
			return err
		}
	}
	return nil
}

// publicAnswering is the function of a tool with `answers`: it returns the argument of that name. `after` maps such an
// argument to the one whose call has to end first, so the calls end only when they run together, in the order it gives.
func publicAnswering(argument string, after map[string]any) func(map[string]any, *ish.Cancellation) (any, error) {
	ended := map[string]chan struct{}{}
	for _, name := range after {
		ended[asString(name)] = make(chan struct{})
	}
	var once sync.Map // a name's channel is closed once
	return func(arguments map[string]any, _ *ish.Cancellation) (any, error) {
		name := asString(arguments[argument])
		answer := name
		if other, waits := after[name]; waits {
			select {
			case <-ended[asString(other)]:
			case <-time.After(30 * time.Second):
				answer = name + " ran alone"
			}
		}
		if done, waited := ended[name]; waited {
			if _, closed := once.LoadOrStore(name, true); !closed {
				close(done)
			}
		}
		return answer, nil
	}
}

// publicAgentOf is the entry's Agent; the returned Sandbox (nil without one) is the caller's to close, like the agent's
// McpClients.
func publicAgentOf(entry map[string]any, replacer *strings.Replacer) (ish.Agent, *ish.Sandbox, error) {
	members := asMap(publicSubstitute(entry["agent"], replacer))
	tools := asSlice(members["tools"])
	delete(members, "tools")
	clients := asSlice(members["mcp_clients"])
	delete(members, "mcp_clients")
	children := asSlice(members["subagent_definitions"])
	delete(members, "subagent_definitions")
	agent, err := viaJSON[ish.Agent](members)
	if err != nil {
		return agent, nil, err
	}
	for _, raw := range children {
		child, err := viaJSON[types.SubagentDefinition](raw)
		if err != nil {
			return agent, nil, err
		}
		agent.SubagentDefinitions = append(agent.SubagentDefinitions, child)
	}
	for _, raw := range tools {
		described := asMap(raw)
		tool := simpleToolOf(described, &simpleCalls{})
		if readOnly, given := described["read_only"].(bool); given {
			tool.ReadOnly = new(readOnly)
		}
		if mutates, given := described["mutates"].(bool); given {
			tool.Mutates = new(mutates)
		}
		if argument := asString(described["answers"]); argument != "" {
			tool.Function = publicAnswering(argument, asMap(described["after"]))
		}
		if limit := described["max_result_chars"]; limit != nil {
			tool.MaxResultChars = new(int(asInt(limit)))
		}
		agent.Tools = append(agent.Tools, tool)
	}
	for _, raw := range clients {
		options, err := viaJSON[ish.McpClientOptions](raw)
		if err != nil {
			return agent, nil, err
		}
		client, err := ish.NewMcpClient(options)
		if err != nil {
			return agent, nil, err
		}
		agent.McpClients = append(agent.McpClients, client)
	}
	if entry["sandbox"] == nil {
		return agent, nil, nil
	}
	options, err := viaJSON[ish.SandboxOptions](publicSubstitute(entry["sandbox"], replacer))
	if err != nil {
		return agent, nil, err
	}
	sandbox, err := ish.NewSandbox(options)
	if err != nil {
		return agent, nil, err
	}
	agent.Sandbox = sandbox
	return agent, sandbox, nil
}

// publicStream streams the run: the events of the listed types, each as its type and the keys of its data in order of
// name, and the stream's result.
func publicStream(agent ish.Agent, prompt string, options types.AgentRunRequest, listed []any) (any, error) {
	stream, err := agent.StreamWith(prompt, options)
	if err != nil {
		return nil, err
	}
	defer stream.Close()
	kept := []any{}
	for event, err := range stream.Events() {
		if err != nil {
			return nil, err
		}
		if slices.Contains(listed, any(event.EventType)) {
			keys := []any{}
			for _, key := range b_sortedKeys(asMap(a_json(event.Data))) {
				keys = append(keys, key)
			}
			kept = append(kept, map[string]any{"event_type": event.EventType, "data_keys": keys})
		}
	}
	result, err := stream.Result()
	if err != nil {
		return nil, err
	}
	return map[string]any{"events": kept, "result": a_json(result)}, nil
}

// publicTrajectory is the run's trajectory, written to the workspace too: the written file holds the same document.
func publicTrajectory(agent ish.Agent, prompt, model, path string) (any, error) {
	run, err := agent.Run(prompt)
	if err != nil {
		return nil, err
	}
	trajectory, err := ish.Trace.TrajectoryWith(run, types.TraceTrajectoryRequest{Model: model, Path: &path})
	if err != nil {
		return nil, err
	}
	text, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var written any
	if err := json.Unmarshal(text, &written); err != nil {
		return nil, err
	}
	answer := a_json(trajectory)
	return map[string]any{"trajectory": answer, "written": reflect.DeepEqual(a_json(written), answer)}, nil
}

// publicSessionTrajectory is a session of the agent with these prompts, and its trajectory, written to path too. The steps
// are compared without their times; `timed` tells that every step had one.
func publicSessionTrajectory(agent ish.Agent, prompts []any, path string) (answer any, err error) {
	session, err := agent.StartSession()
	if err != nil {
		return nil, err
	}
	defer closeInto(&err, session)
	contents, kinds, typed := []any{}, []any{}, []any{}
	for _, prompt := range prompts {
		stream, err := session.Prompt(asString(prompt))
		if err != nil {
			return nil, err
		}
		for event, err := range stream.Events() {
			if err != nil {
				return nil, err
			}
			kind := event.EventType
			payload, err := json.Marshal(event.Data)
			if err != nil {
				return nil, err
			}
			switch kind {
			case "subagent":
				var ended types.SubagentEnded
				if err := json.Unmarshal(payload, &ended); err != nil {
					return nil, err
				}
				typed = append(typed, a_json(ended))
			case "compaction":
				var ended types.CompactionEnded
				if err := json.Unmarshal(payload, &ended); err != nil {
					return nil, err
				}
				typed = append(typed, map[string]any{"archive_id": a_json(ended.ArchiveID)})
			}
			if len(kinds) == 0 || kinds[len(kinds)-1] != kind {
				kinds = append(kinds, kind)
			}
		}
		result, err := stream.Result()
		if err != nil {
			return nil, err
		}
		contents = append(contents, result.Content)
		if err := stream.Close(); err != nil {
			return nil, err
		}
	}
	exported, err := session.TrajectoryWith(types.SessionTrajectoryRequest{Path: &path})
	if err != nil {
		return nil, err
	}
	text, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var written any
	if err := json.Unmarshal(text, &written); err != nil {
		return nil, err
	}
	id, err := session.ID()
	if err != nil {
		return nil, err
	}
	trajectory := asMap(a_json(exported))
	same := reflect.DeepEqual(a_json(written), any(trajectory))
	timed := true
	for _, step := range asSlice(trajectory["steps"]) {
		_, hasTime := asMap(step)["timestamp"].(string)
		timed = timed && hasTime
		delete(asMap(step), "timestamp")
	}
	sameSession := trajectory["session_id"] == a_json(id)
	// the session's id is its own in every run
	whole, err := json.Marshal(trajectory)
	if err != nil {
		return nil, err
	}
	var named any
	if err := json.Unmarshal([]byte(strings.ReplaceAll(string(whole), asString(trajectory["session_id"]), "$session")), &named); err != nil {
		return nil, err
	}
	return map[string]any{
		"contents": contents, "trajectory": named, "written": same,
		"same_session": sameSession, "timed": timed, "kinds": kinds, "typed": typed,
	}, nil
}

// publicAnswer makes the entry's `call`.
func publicAnswer(entry map[string]any, agent ish.Agent, root string) (any, error) {
	prompt := asString(entry["prompt"])
	var options types.AgentRunRequest
	if given := asMap(entry["options"]); given != nil {
		var err error
		if options, err = viaJSON[types.AgentRunRequest](given); err != nil {
			return nil, err
		}
	}
	switch entry["call"] {
	case "configuration":
		answer, err := agent.Configuration()
		if err != nil {
			return nil, err
		}
		// as the SDK writes it back: a member Rust sent as null is a null, not a missing one
		text, err := core.Encode(answer)
		if err != nil {
			return nil, err
		}
		var out any
		err = decodeJSON(text, &out)
		return out, err
	case "stream":
		return publicStream(agent, prompt, options, asSlice(entry["events"]))
	case "trajectory":
		model := asString(asMap(asMap(entry["agent"])["model_config"])["name"])
		return publicTrajectory(agent, prompt, model, filepath.Join(root, "trajectory.json"))
	case "run_async":
		// The functions of a blocking run are called one at a time, those of this one together.
		answer, err := agent.RunWithAsync(prompt, options).Wait()
		return a_json(answer), err
	case "session_trajectory":
		return publicSessionTrajectory(agent, asSlice(entry["prompts"]), filepath.Join(root, "out", "trajectory.json"))
	}
	answer, err := agent.RunWith(prompt, options)
	return a_json(answer), err
}

// publicRun is what the case records of one entry.
func publicRun(entry map[string]any, root string) (map[string]any, error) {
	if err := publicWorkspace(entry, root); err != nil {
		return nil, err
	}
	replacer := strings.NewReplacer("$workspace", root, "$mock", os.Getenv("ISH_CONFORMANCE_MOCK_URL"),
		"$mcp_server", os.Getenv("ISH_CONFORMANCE_MCP_SERVER_LINE"))
	agent, sandbox, err := publicAgentOf(entry, replacer)
	if err != nil {
		return nil, err
	}
	found := map[string]any{}
	answer, err := publicAnswer(entry, agent, root)
	for _, client := range agent.McpClients {
		if closed := client.Close(); closed != nil {
			return nil, closed
		}
	}
	if sandbox != nil {
		if closed := sandbox.Close(); closed != nil {
			return nil, closed
		}
	}
	if err != nil {
		if errorCode(err) == nil {
			return nil, err
		}
		found["code"] = errorCode(err)
		for _, name := range asSlice(entry["error_fields"]) {
			found[asString(name)] = publicMember(a_json(a_details(err)), asString(name))
		}
	} else {
		for _, path := range asSlice(entry["fields"]) {
			found[asString(path)] = publicMember(answer, asString(path))
		}
	}
	if name, given := entry["file"].(string); given {
		// the file of the workspace to report after the run; null when it is not there
		found["file"] = nil
		if text, err := os.ReadFile(filepath.Join(root, name)); err == nil {
			found["file"] = string(text)
		} else if !os.IsNotExist(err) {
			return nil, err
		}
	}
	return found, nil
}

// simplePublicRuns is the public_runs probe.
func simplePublicRuns(_ *IshClient, testCase map[string]any) (map[string]any, error) {
	results := map[string]any{}
	for _, raw := range asSlice(testCase["runs"]) {
		entry := asMap(raw)
		key := asString(entry["key"])
		found, err := publicRun(entry, filepath.Join(simpleStorage(testCase), key))
		if err != nil {
			return nil, err
		}
		results[key] = found
	}
	return results, nil
}
