package tests

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Ports of the McpServer, A2ARouter and ACPServer assertions of sdks/go/{ish,protocols_context,
// ops_coverage_protocols}_test.go onto the generated host classes (host_gen.go), plus tests of the handler table itself.
// Rust parses, dispatches and completes every message; the tests assert what Rust returns and which handler ran.

func rpc(id int, method string, params map[string]any) map[string]any {
	m := map[string]any{"jsonrpc": "2.0", "id": id, "method": method}
	if params != nil {
		m["params"] = params
	}
	return m
}

func mcpResult(t *testing.T, response map[string]any, err error) map[string]any {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
	result, ok := response["result"].(map[string]any)
	if !ok {
		t.Fatalf("no result in %v", response)
	}
	return result
}

func asJSON(v any) string {
	b, _ := json.Marshal(v)
	return string(b)
}

// TestEvalProtocolsHttpServerMetricsAndHostModelAgent (McpServer part)
func TestHostMcpServerToolCallIsCompletedByRust(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-test", "1.0.0")
	var seen map[string]any
	if err := s.AddTool(map[string]any{"name": "add1", "description": "Add one", "inputSchema": map[string]any{"type": "object", "properties": map[string]any{"v": map[string]any{"type": "integer"}}}},
		ish.HostFunc(func(_ context.Context, args map[string]any) (any, error) {
			seen = args
			n, _ := args["v"].(json.Number).Int64()
			return n + 1, nil
		})); err != nil {
		t.Fatal(err)
	}
	response, err := s.HandleRequest(context.Background(), rpc(1, "tools/call", map[string]any{"name": "add1", "arguments": map[string]any{"v": 4}}))
	if !strings.Contains(asJSON(response), "5") || err != nil {
		t.Fatalf("unexpected MCP response: %v err=%v", response, err)
	}
	if len(seen) != 1 || fmt.Sprint(seen["v"]) != "4" {
		t.Fatalf("the tool handler must receive the tool arguments (0.1.2 input): %v", seen)
	}
	listed, err := s.HandleRequest(context.Background(), rpc(2, "tools/list", nil))
	tools, _ := mcpResult(t, listed, err)["tools"].([]any)
	if len(tools) != 1 || tools[0].(map[string]any)["name"] != "add1" {
		t.Fatalf("Rust did not list the descriptor: %v", listed)
	}
}

func TestHostMcpServerResourceBytesAreEncodedByRust(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-test", "1.0.0")
	if err := s.AddResource(map[string]any{"uri": "file://binary", "name": "binary", "mimeType": "application/octet-stream"},
		ish.HostFunc(func(context.Context, map[string]any) (any, error) {
			return ish.McpServerBinaryContent([]byte{0, 127, 255, 10}, "application/octet-stream"), nil
		})); err != nil {
		t.Fatal(err)
	}
	response, err := s.HandleRequest(context.Background(), rpc(2, "resources/read", map[string]any{"uri": "file://binary"}))
	contents, _ := mcpResult(t, response, err)["contents"].([]any)
	if len(contents) != 1 || contents[0].(map[string]any)["blob"] != "AH//Cg==" {
		t.Fatalf("Rust did not encode MCP resource bytes: %v", response)
	}
}

func TestHostMcpServerInvalidResourceOutputIsNormalizedByRust(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-test", "1.0.0")
	if err := s.AddResource(map[string]any{"uri": "file://invalid", "name": "invalid"}, ish.HostFunc(func(context.Context, map[string]any) (any, error) {
		return map[string]any{"contents": []any{map[string]any{"uri": "file://invalid", "text": 4}}}, nil
	})); err != nil {
		t.Fatal(err)
	}
	response, err := s.HandleRequest(context.Background(), rpc(3, "resources/read", map[string]any{"uri": "file://invalid"}))
	e, _ := response["error"].(map[string]any)
	if err != nil || fmt.Sprint(e["code"]) != "-32603" || e["message"] != "Resource read failed" {
		t.Fatalf("Rust did not normalize invalid MCP resource callback output: %v err=%v", response, err)
	}
}

// TestMcpServerPreservesRustDefinitionOrderForDuplicateNames
func TestHostMcpServerFirstRegistrationWinsForDuplicateNames(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-order", "1")
	for _, answer := range []string{"first", "second"} {
		answer := answer
		if err := s.AddTool(map[string]any{"name": "same"}, ish.HostFunc(func(context.Context, map[string]any) (any, error) { return answer, nil })); err != nil {
			t.Fatal(err)
		}
	}
	response, err := s.HandleRequest(context.Background(), rpc(1, "tools/call", map[string]any{"name": "same", "arguments": map[string]any{}}))
	if err != nil || !strings.Contains(asJSON(response), "first") || strings.Contains(asJSON(response), "second") {
		t.Fatalf("MCP callback did not follow Rust's first matching descriptor: %v err=%v", response, err)
	}
}

func TestHostMcpServerTemplatesPromptsCompletionAndInstructions(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-all", "2.0.0")
	s.SetInstructions("be brief")
	var order []string
	h := func(name string, out any) ish.HostHandler {
		return ish.HostFunc(func(_ context.Context, a map[string]any) (any, error) {
			order = append(order, name+"@"+asJSON(a))
			return out, nil
		})
	}
	if err := s.AddTemplate(map[string]any{"uriTemplate": "file:///t/{id}", "name": "t", "mimeType": "text/plain"}, h("template", "template body")); err != nil {
		t.Fatal(err)
	}
	if err := s.AddPrompt(map[string]any{"name": "greet", "arguments": []any{map[string]any{"name": "who"}}},
		h("prompt", []any{map[string]any{"role": "user", "content": map[string]any{"type": "text", "text": "hi"}}})); err != nil {
		t.Fatal(err)
	}
	s.SetCompletion(ish.HostFunc(func(_ context.Context, args map[string]any) (any, error) {
		order = append(order, "completion@"+asJSON(args["reference"])+asJSON(args["argument"]))
		return map[string]any{"completion": map[string]any{"values": []any{"alpha"}}}, nil
	}))
	init, err := s.HandleRequest(context.Background(), rpc(1, "initialize", map[string]any{}))
	result := mcpResult(t, init, err)
	if info, _ := result["serverInfo"].(map[string]any); info["name"] != "go-all" || info["version"] != "2.0.0" || result["instructions"] != "be brief" {
		t.Fatalf("initialize: %v", init)
	}
	read, err := s.HandleRequest(context.Background(), rpc(2, "resources/read", map[string]any{"uri": "file:///t/9"}))
	if c, _ := mcpResult(t, read, err)["contents"].([]any); len(c) != 1 || c[0].(map[string]any)["text"] != "template body" {
		t.Fatalf("template read: %v", read)
	}
	prompt, err := s.HandleRequest(context.Background(), rpc(3, "prompts/get", map[string]any{"name": "greet", "arguments": map[string]any{"who": "x"}}))
	if m, _ := mcpResult(t, prompt, err)["messages"].([]any); len(m) != 1 {
		t.Fatalf("prompt get: %v", prompt)
	}
	complete, err := s.HandleRequest(context.Background(), rpc(4, "completion/complete", map[string]any{
		"ref": map[string]any{"type": "ref/prompt", "name": "greet"}, "argument": map[string]any{"name": "who", "value": "a"}}))
	if c, _ := mcpResult(t, complete, err)["completion"].(map[string]any); fmt.Sprint(c["values"]) != "[alpha]" {
		t.Fatalf("completion: %v", complete)
	}
	if strings.Join(order, ",") != `template@{"id":"9"},prompt@{"who":"x"},completion@{"name":"greet","type":"ref/prompt"}{"name":"who","value":"a"}` {
		t.Fatalf("handlers ran out of order or with other names: %v", order)
	}
}

func TestHostMcpServerHandlerFailureAndMissingHandlerAreRustToolErrors(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-test", "1")
	if err := s.AddTool(map[string]any{"name": "boom"}, ish.HostFunc(func(context.Context, map[string]any) (any, error) { return nil, errors.New("kaput") })); err != nil {
		t.Fatal(err)
	}
	response, err := s.HandleRequest(context.Background(), rpc(1, "tools/call", map[string]any{"name": "boom", "arguments": map[string]any{}}))
	result := mcpResult(t, response, err)
	if result["isError"] != true || !strings.Contains(asJSON(result), "kaput") {
		t.Fatalf("handler failure is not a Rust tool error: %v", response)
	}
	// Listed but never registered with a handler: Rust must not call the host.
	bare := ish.NewMcpServer(open(t), "go-test", "1")
	response, err = bare.HandleRequest(context.Background(), rpc(2, "tools/call", map[string]any{"name": "ghost", "arguments": map[string]any{}}))
	if err != nil {
		t.Fatalf("a missing handler must be a protocol answer, not a call failure: %v", err)
	}
	if asJSON(response) == "" || response["error"] == nil && mcpResult(t, response, nil)["isError"] != true {
		t.Fatalf("unknown tool: %v", response)
	}
}

func TestHostMcpServerNotificationParseErrorAndDescriptorChecks(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-test", "1")
	if r, err := s.HandleRequest(context.Background(), map[string]any{"jsonrpc": "2.0", "method": "notifications/initialized"}); err != nil || r != nil {
		t.Fatalf("a notification needs no response: %v err=%v", r, err)
	}
	r, err := s.HandleRequest(context.Background(), "{not json")
	if e, _ := r["error"].(map[string]any); err != nil || fmt.Sprint(e["code"]) != "-32700" {
		t.Fatalf("Rust did not answer a malformed line with a parse error: %v err=%v", r, err)
	}
	noop := func(context.Context, map[string]any) (any, error) { return nil, nil }
	if s.AddTool(map[string]any{"description": "no name"}, ish.HostFunc(noop)) == nil || s.AddTool(map[string]any{"name": "x"}, nil) == nil ||
		s.AddResource(map[string]any{"name": "no uri"}, ish.HostFunc(func(context.Context, map[string]any) (any, error) { return nil, nil })) == nil || s.AddTemplate(map[string]any{"name": "no template"}, ish.HostFunc(noop)) == nil ||
		s.AddPrompt(map[string]any{"description": "no name"}, ish.HostFunc(noop)) == nil {
		t.Fatal("a descriptor without its key, or a nil handler, must be rejected")
	}
}

func TestHostMcpServerServeStdioFramesLinesAndSkipsNotifications(t *testing.T) {
	s := ish.NewMcpServer(open(t), "stdio", "1")
	_ = s.AddTool(map[string]any{"name": "echo"}, ish.HostFunc(func(_ context.Context, a map[string]any) (any, error) { return a, nil }))
	input := strings.Join([]string{
		`{"jsonrpc":"2.0","id":1,"method":"tools/list"}`,
		`{"jsonrpc":"2.0","method":"notifications/initialized"}`,
		`{not json`,
		`{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"k":"v"}}}`, ""}, "\n")
	var out strings.Builder
	if handled, err := s.ServeStdio(context.Background(), strings.NewReader(input), &out); err != nil || handled != 4 {
		t.Fatal(handled, err)
	}
	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 3 {
		t.Fatalf("expected 3 response lines (list, parse error, call), got %d: %q", len(lines), out.String())
	}
	if !strings.Contains(lines[0], `"echo"`) || !strings.Contains(lines[1], "-32700") || !strings.Contains(lines[2], `\"k\":\"v\"`) && !strings.Contains(lines[2], `"k"`) {
		t.Fatalf("unexpected frames: %q", lines)
	}
	cancelled, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := s.ServeStdio(cancelled, strings.NewReader(`{"jsonrpc":"2.0","id":1,"method":"tools/list"}`+"\n"), &out); err == nil {
		t.Fatal("a cancelled context must stop the serve loop")
	}
}

// TestA2ARouterUsesRustForMessageAndEndpointState / TestCoverageA2ARouterClearDropsHistory
func TestHostA2ARouterSendRunsTheRecipientHandlerAfterRustRoutes(t *testing.T) {
	router, err := ish.NewA2ARouter(open(t), ish.A2aCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	if err := router.RegisterEndpoint("worker", ish.HostFunc(func(_ context.Context, message map[string]any) (any, error) {
		return map[string]any{"received": message["payload"]}, nil
	})); err != nil {
		t.Fatal(err)
	}
	message, err := router.CreateMessage(ish.A2aMessageCreateRequest{Sender: ptr("caller"), Recipient: ptr("worker"), Action: ptr("query"), Payload: map[string]any{"task": "inspect"}, CorrelationId: ptr("corr-1")})
	if err != nil {
		t.Fatal(err)
	}
	sent, err := router.Send(context.Background(), message)
	if err != nil || sent.Status != ish.A2aMessageSendResponseStatusDispatched || asJSON(sent.Result) != `{"received":{"task":"inspect"}}` {
		t.Fatalf("sent=%+v err=%v", sent, err)
	}
	history, err := router.History(ish.A2aHistoryRequest{})
	if err != nil || len(history.Messages) != 1 {
		t.Fatalf("history=%+v err=%v", history, err)
	}
	if removed, err := router.UnregisterEndpoint("worker"); err != nil || !removed {
		t.Fatalf("removed=%v err=%v", removed, err)
	}
	if again, err := router.UnregisterEndpoint("worker"); err != nil || again {
		t.Fatalf("a second unregister must report false: %v err=%v", again, err)
	}
	unknown, err := router.Send(context.Background(), message)
	if err != nil || unknown.Status != ish.A2aMessageSendResponseStatusUnknownRecipient {
		t.Fatalf("Rust must answer unknown_recipient and not call the host: %+v err=%v", unknown, err)
	}
}

func TestHostA2ARouterHistoryFullHandlerFailureAndClear(t *testing.T) {
	c := open(t)
	router, err := ish.NewA2ARouter(c, ish.A2aCreateRequest{MaxBytes: ptr(int64(20))})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	calls := 0
	if err := router.RegisterEndpoint("worker", ish.HostFunc(func(context.Context, map[string]any) (any, error) {
		calls++
		return "ok", nil
	})); err != nil {
		t.Fatal(err)
	}
	message, err := router.CreateMessage(ish.A2aMessageCreateRequest{Sender: ptr("c"), Recipient: ptr("worker"), Action: ptr("a"), Payload: "this message is too large for the byte limit"})
	if err != nil {
		t.Fatal(err)
	}
	sent, err := router.Send(context.Background(), message)
	if err != nil || sent.Status != ish.A2aMessageSendResponseStatusHistoryFull || calls != 0 {
		t.Fatalf("Rust must answer history_full without calling the host: %+v calls=%d err=%v", sent, calls, err)
	}
	if err := router.Clear(); err != nil {
		t.Fatalf("clear: %v", err)
	}
	if h, err := router.History(ish.A2aHistoryRequest{}); err != nil || len(h.Messages) != 0 {
		t.Fatalf("history after clear=%+v err=%v", h, err)
	}
	failing, err := ish.NewA2ARouter(c, ish.A2aCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = failing.Close() })
	_ = failing.RegisterEndpoint("bad", ish.HostFunc(func(context.Context, map[string]any) (any, error) { return nil, errors.New("endpoint down") }))
	message, _ = failing.CreateMessage(ish.A2aMessageCreateRequest{Sender: ptr("c"), Recipient: ptr("bad"), Action: ptr("a")})
	if _, err := failing.Send(context.Background(), message); err == nil || !strings.Contains(err.Error(), "endpoint down") {
		t.Fatalf("a failing endpoint fails the call with its error text: %v", err)
	}
	if failing.RegisterEndpoint("x", nil) == nil {
		t.Fatal("a nil endpoint handler must be rejected")
	}
}

// TestACPServerUsesRustForRPCPlanningAndSessionStatus / TestCoverageACPServerPromptTurnIsCompletedByRust
func TestHostACPServerPromptTurnIsCompletedByRust(t *testing.T) {
	var seenPrompt, seenSession string
	server, err := ish.NewACPServer(open(t))
	if err != nil {
		t.Fatal(err)
	}
	server.SetRunner(func(_ context.Context, prompt, session string) (string, error) {
		seenPrompt, seenSession = prompt, session
		return "answer: " + prompt, nil
	})
	t.Cleanup(func() { _ = server.Close() })
	init, err := server.HandleRPC(context.Background(), `{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}`)
	if err != nil || init["jsonrpc"] != "2.0" || seenPrompt != "" {
		t.Fatalf("initialize needs no agent turn: %v err=%v", init, err)
	}
	created, err := server.HandleRPC(context.Background(), `{"jsonrpc":"2.0","id":2,"method":"session/create","params":{}}`)
	if err != nil {
		t.Fatal(err)
	}
	sid := created["result"].(map[string]any)["sessionId"].(string)
	status, err := server.SessionStatus(sid)
	if err != nil || status == nil || asJSON(status) == "" || !strings.Contains(asJSON(status), "ready") {
		t.Fatalf("status=%+v err=%v", status, err)
	}
	response, err := server.HandleRPC(context.Background(), fmt.Sprintf(`{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":%q,"prompt":"hello"}}`, sid))
	if err != nil || seenPrompt != "hello" || seenSession != sid {
		t.Fatalf("host runner saw %q/%q err=%v", seenPrompt, seenSession, err)
	}
	result, _ := response["result"].(map[string]any)
	if response["jsonrpc"] != "2.0" || fmt.Sprint(response["id"]) != "7" || result["response"] != "answer: hello" || result["sessionId"] != sid {
		t.Fatalf("completion %#v", response)
	}
}

func TestHostACPServerRunnerFailureAndInvalidRequest(t *testing.T) {
	server, err := ish.NewACPServer(open(t))
	if err != nil {
		t.Fatal(err)
	}
	server.SetRunner(func(context.Context, string, string) (string, error) { return "", errors.New("agent down") })
	t.Cleanup(func() { _ = server.Close() })
	created, _ := server.HandleRPC(context.Background(), `{"jsonrpc":"2.0","id":2,"method":"session/create","params":{}}`)
	sid := created["result"].(map[string]any)["sessionId"].(string)
	// A failing runner is a JSON-RPC error answer; the server keeps serving.
	prompt := fmt.Sprintf(`{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":%q,"prompt":"x"}}`, sid)
	failed, err := server.HandleRPC(context.Background(), prompt)
	if err != nil {
		t.Fatalf("a failing runner must not fail the call: %v", err)
	}
	rpcErr, _ := failed["error"].(map[string]any)
	if fmt.Sprint(rpcErr["code"]) != "-32603" || !strings.Contains(fmt.Sprint(rpcErr["message"]), "agent down") || failed["result"] != nil {
		t.Fatalf("failed turn answer: %v", failed)
	}
	if again, err := server.HandleRPC(context.Background(), prompt); err != nil || again["error"] == nil {
		t.Fatalf("the server stops serving after a failed turn: %v %v", again, err)
	}
}

// The handler table is the registered_handlers list: Rust must never call a name the host did not register, even for
// an operation that needs a handler, and an empty table is still sent.
func TestHostOpsSendTheHandlerTableAsRegisteredHandlers(t *testing.T) {
	c := open(t)
	router, _, err := handleOf(c)(c.A2aCreate(ish.A2aCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	_, _ = router.c.A2aEndpointRegister(ish.A2aEndpointRegisterRequest{Handle: router.ID, Name: "worker"})
	created, err := router.c.A2aMessageCreate(ish.A2aMessageCreateRequest{Handle: router.ID, Sender: ptr("c"), Recipient: ptr("worker"), Action: ptr("a")})
	if err != nil {
		t.Fatal(err)
	}
	message := ptRecode[map[string]any](t, created.Message)
	// Rust routes to the registered endpoint, but the host table does not list it: the call fails before the host runs.
	if _, err := router.c.A2aMessageSend(context.Background(), ish.A2aMessageSendRequest{Handle: router.ID, Message: message}, ish.HostHandlers{}); err == nil || !strings.Contains(err.Error(), "no callback registered for A2A endpoint 'worker'") {
		t.Fatalf("Rust must reject an unlisted handler: %v", err)
	}
	ran := false
	sent, err := router.c.A2aMessageSend(context.Background(), ish.A2aMessageSendRequest{Handle: router.ID, Message: message}, hostHandlers(t, map[string]ish.HostHandler{"worker": ish.HostFunc(func(context.Context, map[string]any) (any, error) { ran = true; return 1, nil })}))
	if err != nil || !ran || sent.Status != ish.A2aMessageSendResponseStatusDispatched {
		t.Fatalf("sent=%+v ran=%v err=%v", sent, ran, err)
	}
	// Without a handler table an MCP request that needs no handler still works.
	out, err := c.McpServerHandle(context.Background(), ish.McpServerHandleRequest{Request: rpc(1, "initialize", map[string]any{})}, ish.HostHandlers{})
	if err != nil || out.Response == nil {
		t.Fatalf("initialize needs no handler: %+v err=%v", out, err)
	}
}

// A resource handler receives {uri}, and a []byte result is served as a binary blob with the declared mime type.
func TestHostMcpServerResourceReaderGetsTheURIAndServesBytesAsABlob(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-test", "1.0.0")
	var seenURI string
	if err := s.AddResource(map[string]any{"uri": "file://raw", "name": "raw", "mimeType": "image/png"},
		ish.HostFunc(func(_ context.Context, args map[string]any) (any, error) {
			seenURI, _ = args["uri"].(string)
			return []byte{0, 127, 255, 10}, nil
		})); err != nil {
		t.Fatal(err)
	}
	if err := s.AddTemplate(map[string]any{"uriTemplate": "file:///img/{id}", "name": "img", "mimeType": "image/gif"},
		ish.HostFunc(func(_ context.Context, args map[string]any) (any, error) {
			return []byte("GIF:" + fmt.Sprint(args["id"])), nil
		})); err != nil {
		t.Fatal(err)
	}
	response, err := s.HandleRequest(context.Background(), rpc(1, "resources/read", map[string]any{"uri": "file://raw"}))
	contents, _ := mcpResult(t, response, err)["contents"].([]any)
	if seenURI != "file://raw" || len(contents) != 1 {
		t.Fatalf("uri=%q response=%v", seenURI, response)
	}
	if blob := contents[0].(map[string]any); blob["blob"] != "AH//Cg==" || blob["mimeType"] != "image/png" || blob["text"] != nil {
		t.Fatalf("[]byte must be a binary blob with the descriptor's mime type: %v", blob)
	}
	response, err = s.HandleRequest(context.Background(), rpc(2, "resources/read", map[string]any{"uri": "file:///img/7"}))
	contents, _ = mcpResult(t, response, err)["contents"].([]any)
	if len(contents) != 1 || contents[0].(map[string]any)["blob"] != "R0lGOjc=" || contents[0].(map[string]any)["mimeType"] != "image/gif" {
		t.Fatalf("template bytes must be a blob with the template's mime type: %v", response)
	}
}
