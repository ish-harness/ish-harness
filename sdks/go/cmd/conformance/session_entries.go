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
		return agent.ServeAcpWith(types.SessionServeAcpRequest{SettingsFiles: testCase["settings_files"] == true})
	case "http":
		server, err := agent.ServeHttpWith(types.SessionHttpServerOptions{AllowSessionCwd: new(true), AllowStdioMcpServers: new(true), AuthToken: "conformance"})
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
	calls := &sessionCalls{agent: agent}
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
}

func (c *sessionCalls) run(call map[string]any) (any, error) {
	text := func(member string) string { return asString(call[member]) }
	switch text("do") {
	case "start":
		options := types.AgentSessionOptions{Cwd: text("cwd")}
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
		return c.opened(c.agent.StartSessionWith(options))
	case "load":
		after, _ := call["after_sequence"].(float64)
		session, err := c.agent.LoadSession(text("session_id"))
		return c.openedAfter(session, int(after), err)
	case "event":
		return c.events.Next()
	case "prompt":
		turn, err := c.session.Prompt(text("text"))
		c.turn = turn
		return nil, err
	case "turn_event":
		return c.turn.Next()
	case "cancel":
		return nil, c.session.Cancel()
	case "answer_permission":
		return nil, c.session.AnswerPermission(text("request_id"), types.PermissionOptionId(text("option_id")))
	case "set_mode":
		return c.session.SetMode(types.SessionMode(text("mode")))
	case "set_config":
		return c.session.SetConfig(text("key"), text("value"))
	case "answer_question":
		items, _ := call["selected"].([]any)
		selected := make([]string, len(items))
		for i, item := range items {
			selected[i] = asString(item)
		}
		return c.session.AnswerQuestionWith(text("request_id"), types.SessionAnswerQuestionRequest{Selected: selected})
	case "answer_plan":
		mode := types.ApprovedPlanMode(text("mode"))
		return c.session.AnswerPlanWith(text("request_id"), types.PlanDecision(text("decision")), types.SessionAnswerPlanRequest{Mode: &mode})
	case "restore_checkpoint":
		return c.session.RestoreCheckpoint(text("checkpoint_id"), types.RestoreScope(text("restore")))
	case "clear_checkpoint_files":
		return c.session.ClearCheckpointFiles()
	case "enqueue":
		delivery, id := types.MessageDelivery(text("delivery")), text("message_id")
		parts := []types.ContentPart{types.TextPart{Type: "text", Text: text("text")}}
		return c.session.EnqueueWith(parts, types.SessionEnqueueRequest{Delivery: &delivery, MessageID: &id})
	case "add_folder":
		return c.session.RegisterFolder(text("path"))
	case "set_trust":
		return c.session.SetTrust(text("path"), types.TrustDecision(text("decision")), text("content_hash"))
	case "jobs":
		return c.session.Jobs()
	case "end_job":
		return c.session.EndJob(text("job_id"))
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
		return c.session.CompactWith(types.SessionCompactRequest{Instructions: text("instructions")})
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
