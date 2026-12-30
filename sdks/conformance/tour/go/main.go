// Every public symbol of the proposed ish API in one program (Go).
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"sort"
	"strconv"
	"strings"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}

func must[T any](value T, err error) T {
	if err != nil {
		panic(err)
	}
	return value
}

// ---- 0. Output: every value is printed through one canonical rendering -----------------------
// Strings print as they are; everything else as compact JSON: sorted keys, no null members, integral numbers without a fraction.
func render(value any) {
	raw, err := json.Marshal(value)
	if err != nil {
		panic(err)
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	var tree any
	if err := decoder.Decode(&tree); err != nil {
		panic(err)
	}
	if text, ok := tree.(string); ok {
		fmt.Print(text + "\n")
		return
	}
	fmt.Print(canonical(tree) + "\n")
}

func canonical(v any) string {
	switch x := v.(type) {
	case nil:
		return "null"
	case bool:
		return strconv.FormatBool(x)
	case string:
		var b strings.Builder
		b.WriteByte('"')
		for _, r := range x {
			switch {
			case r == '"':
				b.WriteString(`\"`)
			case r == '\\':
				b.WriteString(`\\`)
			case r == '\b':
				b.WriteString(`\b`)
			case r == '\f':
				b.WriteString(`\f`)
			case r == '\n':
				b.WriteString(`\n`)
			case r == '\r':
				b.WriteString(`\r`)
			case r == '\t':
				b.WriteString(`\t`)
			case r < 0x20:
				fmt.Fprintf(&b, `\u%04x`, r)
			default:
				b.WriteRune(r)
			}
		}
		b.WriteByte('"')
		return b.String()
	case json.Number:
		if i, err := x.Int64(); err == nil {
			return strconv.FormatInt(i, 10)
		}
		f, _ := strconv.ParseFloat(x.String(), 64)
		if f == math.Trunc(f) && math.Abs(f) < 1e15 {
			return strconv.FormatInt(int64(f), 10)
		}
		return strconv.FormatFloat(f, 'f', -1, 64)
	case []any:
		parts := make([]string, len(x))
		for i, item := range x {
			parts[i] = canonical(item)
		}
		return "[" + strings.Join(parts, ",") + "]"
	case map[string]any:
		keys := make([]string, 0, len(x))
		for k, item := range x {
			if item != nil {
				keys = append(keys, k)
			}
		}
		sort.Strings(keys)
		parts := make([]string, len(keys))
		for i, k := range keys {
			parts[i] = canonical(k) + ":" + canonical(x[k])
		}
		return "{" + strings.Join(parts, ",") + "}"
	}
	panic(fmt.Sprintf("render: unexpected %T", v))
}

// ---- 1. Tools and subagents: plain functions --------------------------------------------
func getWeather(args map[string]any, _ *ish.Cancellation) (any, error) {
	return fmt.Sprintf("Sunny in %v", args["city"]), nil
}

func fetchPage(args map[string]any, _ *ish.Cancellation) (any, error) {
	return ish.Web.FetchPage(fmt.Sprint(args["url"]))
}

func research(args map[string]any, _ *ish.Cancellation) (any, error) {
	return fmt.Sprintf("Notes on %v", args["prompt"]), nil
}

func edit(map[string]any, *ish.Cancellation) (any, error) { return "Looks good.", nil }

func planStep(args map[string]any, _ *ish.Cancellation) (any, error) {
	return map[string]any{"city": args["city"], "days": 3}, nil
}

func main() {
	weather := ish.Tool{Name: "get_weather", Description: "Current weather for a city.", Parameters: "city: string", Function: getWeather}
	page := ish.Tool{Name: "fetch_page", Description: "Fetch a web page.", Parameters: "url: string", Function: fetchPage, ReadOnly: new(true), IsAsync: true}

	// ---- 2. The agent: one value; objects and strings are members -----------------------
	context := must(ish.NewContext(ish.ContextOptions{}))
	memory := must(ish.NewMemory(ish.MemoryOptions{}))
	plan := must(ish.NewPlan())
	events := must(ish.NewEventBus(ish.EventBusOptions{}))
	sandbox := must(ish.NewSandbox(ish.SandboxOptions{RootDir: new("./work")}))
	persistence := must(ish.NewPersistence(ish.PersistenceOptions{Path: "ish.db"}))

	agent := ish.Agent{
		Name:         new("assistant"),
		Model:        "openai:gpt-4o",
		Instructions: new("You are a helpful assistant."),
		Tools:        []ish.Tool{weather, page},
		Subagents: []ish.Subagent{
			{Name: "researcher", Description: "Researches a topic.", Function: research},
			{Name: "editor", Description: "Edits a draft.", Function: edit, IsAsync: true},
		},
		Context: context, Memory: memory, Sandbox: sandbox, Plan: plan, EventBus: events, Persistence: persistence,
		SkillPaths: []string{"./skills"}, McpServers: []string{"npx -y mcp-server-time"}, Web: true, MaxTurns: new(12),
	}

	var result ish.AgentRunResponse = must(agent.Run("What's the weather in Oslo?"))
	render(result.Content)
	render(must(agent.RunWith("And tomorrow?", types.AgentRunRequest{History: result.History})).Content)

	cancellation := must(ish.NewCancellation())
	var stream *ish.AgentStream = must(agent.StreamWith("Plan a trip to Oslo.", types.AgentRunRequest{Cancellation: cancellation}))
	for event, err := range stream.Events() {
		var e ish.StreamEvent = must(event, err)
		render(e.EventType)
	}
	render(must(stream.Result()).Content)

	render(must(agent.RunAsync("Fetch https://example.com and summarise it.").Wait()).Content)

	precise := ish.Agent{ModelConfig: &ish.ModelConfig{Provider: new(ish.ProviderKindOpenaiResponses), Name: new("gpt-5"), Timeout: new(180.0)}}
	_ = precise
	render(must(ish.Model{Model: "openai:gpt-4o"}.Generate("Say hello.")))
	render(must(ish.RemoteAgent{URL: new("https://agents.example.com/a2a")}.Run("Summarise today's tickets.")))

	// ---- 3. State the agent reads and writes --------------------------------------------
	must(context.Set("plan", map[string]any{"steps": 3}))
	render(must(context.Get("plan")))
	check(memory.Store("policy", "All changes need a review."))
	render(must(memory.PromptText()))
	must(sandbox.WriteFile("notes.txt", "hello"))
	render(must(sandbox.ReadFile("notes.txt")))
	render(must(sandbox.Execute("ls")))
	box := must(ish.NewSandboxBackend(ish.SandboxBackendOptions{
		Execute: func(types.SandboxCommand) (types.SandboxCommandResult, error) { // the application runs the command where it wants
			return types.SandboxCommandResult{ExitCode: 0}, nil
		},
		UploadFiles:   func(types.SandboxUpload) ([]types.SandboxFile, error) { return nil, nil },
		DownloadFiles: func(types.SandboxDownload) ([]types.SandboxFile, error) { return nil, nil },
		WorkingDir:    new("/work"),
	}))
	render(must(must(ish.NewSandbox(ish.SandboxOptions{Backend: box})).WorkingDir()))
	must(plan.UpdateSteps([]types.PlanStepUpdate{{Title: "Research", Status: "done"}}))
	render(must(plan.Markdown()))
	must(events.Subscribe("orders.*"))
	must(events.Publish("orders.created", map[string]any{"id": 1}))
	skills := must(ish.NewSkills())
	must(skills.AddSearchPath("./skills"))
	render(must(skills.Activate("data-analyst")).Content)

	// ---- 4. Documents and notes ---------------------------------------------------------
	render(must(must(ish.NewDocumentIndex("./docs/guide.md", ish.DocumentIndexOptions{})).Search("install")))
	pad := must(ish.NewScratchpad(ish.ScratchpadOptions{}))
	check(pad.Set("draft", "v1"))
	render(must(pad.Get("draft")))
	render(must(must(ish.NewAgentsMd(ish.AgentsMdOptions{Path: "AGENTS.md"})).Load()))

	// ---- 5. Data, security and policy ----------------------------------------------------
	objects := must(ish.NewObjectTable(ish.ObjectTableOptions{}))
	render(must(objects.Get(must(objects.Store("large tool output")))))
	blobs := must(ish.NewBlobTable(ish.BlobTableOptions{}))
	render(must(blobs.Get(must(blobs.Store("report body")).Reference)))
	masker := must(ish.NewSecretMasker(ish.SecretMaskerOptions{}))
	must(masker.Register("sk-live-123"))
	render(must(masker.Mask("key is sk-live-123")))
	render(must(ish.Security.SanitizeWith("mail me at ann@example.com", types.SecuritySanitizeRequest{MaskPii: new(true)})))
	render(must(must(ish.NewDataPolicy(ish.DataPolicyOptions{})).Check("fetch_page", "send_email")))
	render(must(must(ish.NewPermissions(ish.PermissionsOptions{})).Check("/etc/hosts")))
	render(must(must(ish.NewGuardrail(ish.GuardrailOptions{DeniedCommands: []string{"rm -rf"}})).Check("rm -rf /")))
	render(must(must(ish.NewCycleDetector(ish.CycleDetectorOptions{})).Record("get_weather")))
	render(must(ish.CodeEvaluator.Eval("2 + 2")))

	// ---- 6. Workflows, jobs and durable state --------------------------------------------
	graph := must(ish.NewGraph(ish.GraphOptions{Entry: new("plan")}))
	must(graph.AddNode("plan", planStep))
	must(graph.AddNodeWith("book", planStep, types.WorkflowGraphAddNodeRequest{RequiresApproval: true}))
	must(graph.AddEdge("plan", "book"))
	must(graph.AddEdge("book", "END"))
	workflow := must(ish.NewWorkflow("trip-1", ish.WorkflowOptions{}))
	paused := must(workflow.RunGraph(graph, map[string]any{"city": "Oslo"}))
	render(paused.Status)
	if paused.Status != types.GraphRunStatusPendingApproval || paused.SnapshotID == nil {
		panic("the run did not pause for approval")
	}
	check(workflow.Approve(*paused.SnapshotID))
	check(persistence.SaveSnapshot("snapshot-1", map[string]any{"snapshot_id": "snapshot-1", "status": "pending_approval",
		"pending_actions": []any{map[string]any{"id": "call-1", "name": "delete_files", "arguments": map[string]any{"path": "/tmp/demo"}}}}))
	render(must(must(ish.NewApprovalSession(persistence, "snapshot-1", true, ish.ApprovalSessionOptions{})).Inspect()).Blocked)
	must((&ish.SideEffect{Persistence: persistence}).Execute("intent-1", "step-1", "send_email", "stable_idempotency",
		func(map[string]any, *ish.Cancellation) (any, error) { return map[string]any{"sent": true}, nil }))
	fleet := must(ish.NewFleet([]ish.Subagent{{Name: "researcher", Description: "Researches a topic.", Function: research}}, ish.FleetOptions{}))
	render(must(fleet.Launch("researcher", "Rust FFI")))
	must(fleet.Drain())
	render(must(fleet.List()))

	// ---- 7. Messaging and protocols ------------------------------------------------------
	mailbox := must(ish.NewMailbox(ish.MailboxOptions{}))
	must(mailbox.Send("jobs", map[string]any{"id": 1}))
	render(must(mailbox.Pop()))
	durable := must(ish.NewMailbox(ish.MailboxOptions{Path: new("./mailbox.db")}))
	must(durable.Send("jobs", map[string]any{"id": 2}))
	render(must(durable.Pop()))
	router := must(ish.NewA2aRouter(ish.A2aRouterOptions{}))
	must(router.RegisterEndpoint("planner"))
	planner := ish.Tool{Name: "planner", Description: "Plans a trip.", Function: func(map[string]any, *ish.Cancellation) (any, error) { return "planned", nil }}
	render(must(router.Send(types.A2aMessageInput{Sender: "me", Recipient: "planner", Action: new("plan"), Payload: map[string]any{}},
		[]ish.Tool{planner})))
	render(must(must(ish.NewMcpServer(ish.McpServerOptions{ServerName: "weather"})).ServeStdio([]ish.Tool{weather})))
	render(must(must(ish.NewMcpClient(ish.McpClientOptions{Command: new("npx -y mcp-server-time")})).Tools()))
	render(must(ish.AguiEvent{EventType: new(types.AguiEventTypeToken), Data: map[string]any{"text": "Hi"}}.Sse()))
	render(must(must(ish.NewAguiStream()).Emit("token")))
	render(must(ish.Trace.Parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")))

	// ---- 8. Servers, evaluation and observability ----------------------------------------
	serve := ish.Tool{Name: "run", Description: "Run the agent on a prompt.", Parameters: "prompt: string", Function: func(args map[string]any, _ *ish.Cancellation) (any, error) {
		response, err := agent.Run(fmt.Sprint(args["prompt"]))
		return response.Content, err
	}}
	render(must(must(ish.NewHttpServer([]ish.Tool{serve}, ish.HttpServerOptionsInit{})).Start()))
	render(must(must(ish.NewControlPlaneServer(ish.ControlPlaneServerOptions{Port: 8787})).Status()))
	render(must(ish.Evaluation.EvaluateCase(map[string]any{"input": "2+2", "expected_output_contains": "4"}, map[string]any{"content": "4"})))
	run := must(ish.Evaluation.PrepareRun([]types.EvalCase{{Input: "2+2", ExpectedOutputContains: new("4")}}))
	must(run.RecordCase(map[string]any{"content": "4"}))
	render(must(run.Finish()))
	render(must(ish.Decisions.Decide("I want a refund.", []types.DecisionQuestion{{Type: "choice", Name: "intent",
		Instructions: "Pick the intent.", Choices: []string{"refund", "question"}}})))
	render(must(must(ish.NewMetrics()).Snapshot()))
	render(must(must(ish.NewOtelExporter(ish.OtelExporterOptions{ServiceName: new("demo"), ExportToMemory: true})).ExportedSpans()))

	// ---- 9. Errors -------------------------------------------------------------------------
	deleteFiles := ish.Tool{Name: "delete_files", Description: "Delete files.", Parameters: "path: string", RequiresApproval: true,
		Function: func(map[string]any, *ish.Cancellation) (any, error) { return "deleted", nil }}
	_, err := ish.Agent{Model: "openai:gpt-4o", Tools: []ish.Tool{deleteFiles}}.Run("Delete the files in /tmp/demo.")
	if approval, ok := errors.AsType[*isherrors.ApprovalRequiredError](err); ok && approval.Details != nil {
		render("needs approval: " + approval.Details.Reason)
	}
	cancellation.Cancel()
}
