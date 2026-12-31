package main

import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// sessionEntries is the case kind `session_entries`: one agent whose sessions are driven through one entry point (`entry`: sdk, http or
// acp). run.py is the client of all three (see session_entries.py). `http` prints the port of Agent.ServeHttp and serves until standard
// input ends; `acp` is Agent.ServeAcp; `sdk` runs the calls that arrive as JSON lines on standard input, one line of answer each.
func sessionEntries(testCase map[string]any) (closeErr error) {
	store, err := ish.NewPersistence(ish.PersistenceOptions{Path: filepath.Join(asString(testCase["storage_path"]), "sessions.db")})
	if err != nil {
		return err
	}
	defer closeInto(&closeErr, store)
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: new(asString(testCase["workspace"]))})
	if err != nil {
		return err
	}
	defer closeInto(&closeErr, sandbox)
	plan, err := ish.NewPlan()
	if err != nil {
		return err
	}
	defer closeInto(&closeErr, plan)
	window, err := testCase["context_window_tokens"].(json.Number).Int64()
	if err != nil {
		return err
	}
	config := map[string]any{"provider": "openai_chat", "name": "gpt-4.1"}
	if testCase["keyless"] == nil {
		config["base_url"], config["api_key"] = os.Getenv("ISH_CONFORMANCE_MOCK_URL"), "conformance-test-key"
	}
	agent := ish.Agent{Name: new("conformance-session"), Instructions: new("answer briefly"), ModelConfig: config,
		Persistence: store, Sandbox: sandbox, Plan: plan, ContextWindowTokens: new(int(window))}
	if len(asSlice(testCase["tools"])) > 0 {
		functions := newObservedAgent(testCase)
		agent.Tools = functions.tools(asSlice(testCase["tools"]))
		if testCase["model"] != nil {
			agent.ModelConfig, agent.ModelHandler = nil, functions.model
		}
	}
	if limit, ok := testCase["max_tool_result_chars"].(json.Number); ok {
		chars, err := limit.Int64()
		if err != nil {
			return err
		}
		agent.MaxToolResultChars = new(int(chars))
	}
	if secret, ok := testCase["secret"].(string); ok {
		masker, err := ish.NewSecretMasker(ish.SecretMaskerOptions{})
		if err != nil {
			return err
		}
		defer closeInto(&closeErr, masker)
		if _, err := masker.Register(secret); err != nil {
			return err
		}
		agent.SecretMasker = masker
	}
	for _, raw := range asSlice(testCase["subagent_definitions"]) {
		child, err := viaJSON[types.SubagentDefinition](raw)
		if err != nil {
			return err
		}
		agent.SubagentDefinitions = append(agent.SubagentDefinitions, child)
	}
	if given := asSlice(testCase["skills"]); len(given) > 0 {
		skills, err := ish.NewSkills()
		if err != nil {
			return err
		}
		defer closeInto(&closeErr, skills)
		for _, item := range given {
			skill := asMap(item)
			described := types.SkillsRegisterRequest{Description: asString(skill["description"])}
			if err := skills.RegisterWith(asString(skill["name"]), asString(skill["content"]), described); err != nil {
				return err
			}
		}
		agent.Skills = skills
	}
	switch asString(testCase["entry"]) {
	case "acp":
		return agent.ServeAcpWith(types.SessionServeAcpRequest{SettingsFiles: testCase["settings_files"] == true, AuthEnvNames: entryNames(testCase["auth_env_names"])})
	case "http":
		server, err := agent.ServeHttpWith(types.SessionHttpServerOptions{AllowSessionCwd: new(true), AllowStdioMcpServers: new(true), AuthToken: new("conformance")})
		if err != nil {
			return err
		}
		defer closeInto(&closeErr, server)
		address, err := server.Address()
		if err != nil {
			return err
		}
		if err := sayLine(map[string]any{"port": address.Port}); err != nil {
			return err
		}
		_, err = io.Copy(io.Discard, os.Stdin)
		return err
	}
	calls := &sessionCalls{agent: agent, asynchronous: len(asSlice(testCase["tools"])) > 0}
	lines := bufio.NewScanner(os.Stdin)
	for lines.Scan() {
		var call map[string]any
		if err := json.Unmarshal(lines.Bytes(), &call); err != nil {
			return err
		}
		value, err := calls.run(call)
		answer := map[string]any{"ok": value}
		if err != nil {
			ishErr, ok := errors.AsType[*isherrors.Error](err)
			if !ok {
				return err
			}
			answer = map[string]any{"code": errorCode(err), "error": ishErr.Message()}
		}
		if err := sayLine(answer); err != nil {
			return err
		}
	}
	return lines.Err()
}

func sayLine(value any) error {
	encoded, err := encodeJSON(value)
	if err != nil {
		return err
	}
	_, err = fmt.Println(encoded)
	return err
}

type sessionCalls struct {
	agent   ish.Agent
	session *ish.AgentSession
	events  *ish.SessionEventStream
	turn    *ish.AgentStream
	// An agent with functions of its own calls the handle's controls in their async forms.
	asynchronous bool
}

func (c *sessionCalls) run(call map[string]any) (any, error) {
	text := func(member string) string { return asString(call[member]) }
	switch text("do") {
	case "cancel", "answer_permission", "set_mode", "set_config", "config", "jobs", "end_job", "rules", "delete_rule":
		return c.control(call)
	case "start":
		options := types.AgentSessionOptions{Cwd: new(text("cwd"))}
		if interactive, ok := call["interactive"].(bool); ok {
			options.Interactive = interactive
		}
		if commands, ok := call["commands"].(bool); ok {
			options.Commands = commands
		}
		if read, ok := call["settings_files"].(bool); ok {
			options.SettingsFiles = read
		}
		if folders, ok := call["additional_folders"].([]any); ok {
			for _, folder := range folders {
				options.AdditionalFolders = append(options.AdditionalFolders, asString(folder))
			}
		}
		if given, ok := call["mcp_servers"]; ok {
			servers, err := mcpServers(given)
			if err != nil {
				return nil, err
			}
			options.McpServers = servers
		}
		return c.opened(c.agent.StartSessionWith(options))
	case "enqueue_parts":
		parts, err := promptParts(call["parts"])
		if err != nil {
			return nil, err
		}
		id := text("message_id")
		return c.session.EnqueueWith(parts, types.SessionEnqueueRequest{MessageID: &id})
	case "resend_queued":
		queue, err := c.session.Queue()
		if err != nil {
			return nil, err
		}
		read := queue.Messages[0].Parts
		edited := append([]types.PromptPart{}, read...)
		words := text("text")
		edited[0].Text = &words
		updated, err := c.session.UpdateQueuedWith(text("message_id"), types.SessionUpdateQueuedRequest{Parts: edited})
		if err != nil {
			return nil, err
		}
		return map[string]any{"queued": a_json(read), "updated": a_json(updated.Parts)}, nil
	case "resend_restored":
		list, err := c.session.Checkpoints()
		if err != nil {
			return nil, err
		}
		restored, err := c.session.RestoreCheckpoint(list.Checkpoints[0].CheckpointID, types.RestoreScope("conversation"))
		if err != nil {
			return nil, err
		}
		prompt := restored.Conversation.Prompt
		turn, err := c.session.PromptParts(prompt)
		if err != nil {
			return nil, err
		}
		var started any
		for {
			event, err := turn.Next()
			if err == io.EOF || (err == nil && event == nil) {
				break
			}
			if err != nil {
				return nil, err
			}
			if event.EventType == "turn_start" {
				payload, err := json.Marshal(event.Data)
				if err != nil {
					return nil, err
				}
				var read types.TurnStart
				if err := json.Unmarshal(payload, &read); err != nil {
					return nil, err
				}
				started = a_json(read.Prompt)
			}
		}
		return map[string]any{"restored": a_json(prompt), "started": started}, nil
	case "update_parts":
		parts, err := promptParts(call["parts"])
		if err != nil {
			return nil, err
		}
		return c.session.UpdateQueuedWith(text("message_id"), types.SessionUpdateQueuedRequest{Parts: parts})
	case "prompt_parts":
		parts, err := promptParts(call["parts"])
		if err != nil {
			return nil, err
		}
		_, err = c.session.PromptParts(parts)
		return nil, err
	case "typed_prompts":
		session, err := c.agent.LoadSession(text("session_id"))
		if err != nil {
			return nil, err
		}
		events, err := session.EventsWith(types.SessionEventsRequest{AfterSequence: new(0)})
		if err != nil {
			return nil, err
		}
		read := func(data any) (any, error) {
			payload, err := json.Marshal(data)
			if err != nil {
				return nil, err
			}
			var turn types.TurnStart
			if err := json.Unmarshal(payload, &turn); err != nil {
				return nil, err
			}
			return a_json(turn.Prompt), nil
		}
		for {
			event, err := events.Next()
			if err != nil {
				return nil, err
			}
			if event.Kind != "turn_start" {
				continue
			}
			stored, err := read(event.Payload)
			if err != nil {
				return nil, err
			}
			later, err := read(call["later"])
			if err != nil {
				return nil, err
			}
			return map[string]any{"stored": stored, "later": later}, session.Close()
		}
	case "load":
		after, _ := call["after_sequence"].(float64)
		var request types.SessionLoadRequest
		if given, ok := call["mcp_servers"]; ok {
			servers, err := mcpServers(given)
			if err != nil {
				return nil, err
			}
			request.McpServers = servers
		}
		session, err := c.agent.LoadSessionWith(text("session_id"), request)
		return c.openedAfter(session, int(after), err)
	case "event":
		return c.events.Next()
	case "prompt":
		turn, err := c.session.Prompt(text("text"))
		c.turn = turn
		return nil, err
	case "turn_event":
		return c.turn.Next()
	case "answer_question":
		var answer types.SessionAnswerQuestionRequest
		if items, ok := call["selected"].([]any); ok {
			for _, item := range items {
				answer.Selected = append(answer.Selected, asString(item))
			}
		}
		if words, ok := call["text"].(string); ok {
			answer.Text = words
		}
		return c.session.AnswerQuestionWith(text("request_id"), answer)
	case "answer_plan":
		var answer types.SessionAnswerPlanRequest
		if given, ok := call["mode"].(string); ok {
			mode := types.ApprovedPlanMode(given)
			answer.Mode = &mode
		}
		if words, ok := call["text"].(string); ok {
			answer.Text = words
		}
		return c.session.AnswerPlanWith(text("request_id"), types.PlanDecision(text("decision")), answer)
	case "restore_checkpoint":
		return c.session.RestoreCheckpoint(text("checkpoint_id"), types.RestoreScope(text("restore")))
	case "clear_checkpoint_files":
		return c.session.ClearCheckpointFiles()
	case "enqueue":
		delivery, id := types.MessageDelivery(text("delivery")), text("message_id")
		words := text("text")
		parts := []types.PromptPart{{Type: "text", Text: &words}}
		return c.session.EnqueueWith(parts, types.SessionEnqueueRequest{Delivery: &delivery, MessageID: &id})
	case "add_folder":
		return c.session.RegisterFolder(text("path"))
	case "set_trust":
		return c.session.SetTrust(text("path"), types.TrustDecision(text("decision")), text("content_hash"))
	case "fork":
		source := c.session
		var at types.SessionForkRequest
		if checkpoint, ok := call["checkpoint_id"].(string); ok {
			at.CheckpointID = &checkpoint
		}
		copied, err := c.opened(source.ForkWith(at))
		if err != nil {
			return nil, err
		}
		return copied, source.Close()
	case "set_title":
		return c.session.SetTitle(text("title"))
	case "compact":
		return c.session.CompactWith(types.SessionCompactRequest{Instructions: new(text("instructions"))})
	case "job_output":
		return c.session.JobOutput(text("job_id"))
	case "history":
		var page types.SessionHistoryRequest
		if before, ok := call["before"].(float64); ok {
			page.Before = new(int(before))
		}
		if limit, ok := call["limit"].(float64); ok {
			page.Limit = new(int(limit))
		}
		return c.session.HistoryWith(page)
	case "search":
		return c.agent.SearchSessions(text("query"))
	case "close":
		return nil, c.session.Close()
	}
	return nil, fmt.Errorf("unknown call %v", call)
}

// A control of the handle, in its sync or its async form.
func (c *sessionCalls) control(call map[string]any) (any, error) {
	text := func(member string) string { return asString(call[member]) }
	s, later := c.session, c.asynchronous
	switch text("do") {
	case "cancel":
		if later {
			_, err := s.CancelAsync().Wait()
			return nil, err
		}
		return nil, s.Cancel()
	case "answer_permission":
		option := types.PermissionOptionId(text("option_id"))
		if later {
			_, err := s.AnswerPermissionAsync(text("request_id"), option).Wait()
			return nil, err
		}
		return nil, s.AnswerPermission(text("request_id"), option)
	case "set_mode":
		if later {
			return s.SetModeAsync(types.SessionMode(text("mode"))).Wait()
		}
		return s.SetMode(types.SessionMode(text("mode")))
	case "set_config":
		if later {
			return s.SetConfigAsync(text("key"), text("value")).Wait()
		}
		return s.SetConfig(text("key"), text("value"))
	case "config":
		if later {
			return s.ConfigAsync().Wait()
		}
		return s.Config()
	case "rules":
		if later {
			return s.RulesAsync().Wait()
		}
		return s.Rules()
	case "delete_rule":
		if later {
			_, err := s.DeleteRuleAsync(text("rule_id")).Wait()
			return nil, err
		}
		return nil, s.DeleteRule(text("rule_id"))
	case "jobs":
		if later {
			return s.JobsAsync().Wait()
		}
		return s.Jobs()
	}
	if later {
		return s.EndJobAsync(text("job_id")).Wait()
	}
	return s.EndJob(text("job_id"))
}

// The MCP servers as the SDK's type; an empty list stays a list.
func mcpServers(given any) ([]types.McpServerSpec, error) {
	payload, err := json.Marshal(given)
	if err != nil {
		return nil, err
	}
	var servers []types.McpServerSpec
	return servers, json.Unmarshal(payload, &servers)
}

// The parts as the SDK's type.
func promptParts(given any) ([]types.PromptPart, error) {
	payload, err := json.Marshal(given)
	if err != nil {
		return nil, err
	}
	var parts []types.PromptPart
	return parts, json.Unmarshal(payload, &parts)
}

func (c *sessionCalls) opened(session *ish.AgentSession, err error) (any, error) {
	return c.openedAfter(session, 0, err)
}

func (c *sessionCalls) openedAfter(session *ish.AgentSession, after int, err error) (any, error) {
	if err != nil {
		return nil, err
	}
	events, err := session.EventsWith(types.SessionEventsRequest{AfterSequence: new(after)})
	if err != nil {
		return nil, err
	}
	c.session, c.events = session, events
	return session.ID()
}

func entryNames(given any) (names []string) {
	items, _ := given.([]any)
	for _, item := range items {
		names = append(names, asString(item))
	}
	return names
}
