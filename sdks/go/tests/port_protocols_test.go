package tests

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os/exec"
	"strings"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/native"
)

// Ports of the MCP, A2A, ACP, remote-agent, subagent and ABI assertions in sdks/go/{ish,protocols_context,
// ops_coverage_protocols,ops_coverage_security,ops_mutation_persistence}_test.go.
//
// The old McpServer, A2ARouter and ACPServer classes paired one Rust planning operation with a host callback and
// one Rust completion operation. The generated SDK has no such classes, so these tests drive the same operations
// in the same order and keep every assertion on what Rust returns. See sdks/generator/TEST_PORT_LEDGER.md.

// TestClientAndAbiSchema
func TestPortClientAndAbiSchema(t *testing.T) {
	c := open(t)
	if ver := c.ABIVersion(); (ver >> 16) != native.ABIMajor {
		t.Fatalf("unexpected ABI version 0x%08X", ver)
	}
	schema, err := c.AbiSchema(ish.AbiSchemaRequest{})
	if err != nil {
		t.Fatalf("AbiSchema failed: %v", err)
	}
	if schema.AbiVersion == "" {
		t.Fatalf("expected abi_version in schema, got %+v", schema)
	}
	val, err := c.AbiValidate(ish.AbiValidateRequest{Operation: "crypto.sha256", Payload: map[string]any{"text": "hello"}})
	if err != nil {
		t.Fatalf("AbiValidate failed: %v", err)
	}
	if !val.Valid {
		t.Fatalf("expected valid=true, got %+v", val)
	}
}

// TestInvokeDelegatesEmptyOperationValidationToRust
func TestPortInvokeDelegatesEmptyOperationValidationToRust(t *testing.T) {
	c := open(t)
	_, err := c.Invoke("  ", nil)
	if err == nil || err.Error() != "Unknown operation '  '" {
		t.Fatalf("empty operation should be rejected by the Rust dispatcher, got %v", err)
	}
}

// TestStandaloneSubagentOperationsAreAvailableInGo
func TestPortStandaloneSubagentOperations(t *testing.T) {
	c := open(t)
	schema, err := c.SubagentTaskSchema(ish.SubagentTaskSchemaRequest{
		Standalone:    ptr(true),
		HostSubagents: []ish.SubagentTaskSchemaRequestHostSubagentsItem{{Name: "reviewer", ReturnDirect: ptr(true)}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if schema.Tool == nil || schema.Tool.Name != "reviewer" || !schema.Tool.ReturnDirect {
		t.Fatalf("unexpected standalone descriptor: %+v", schema.Tool)
	}
	normalized, err := c.SubagentTaskNormalize(ish.SubagentTaskNormalizeRequest{
		Standalone: ptr(true), Arguments: map[string]any{"task": "", "context": ""},
	})
	if err != nil || normalized.Prompt != "" || normalized.Context == nil || *normalized.Context != "" {
		t.Fatalf("normalize = %+v, %v", normalized, err)
	}
}

// TestRemoteAgentLeavesURLAndTimeoutDefaultToRust
func TestPortRemoteAgentLeavesURLAndTimeoutDefaultToRust(t *testing.T) {
	c := open(t)
	paths := make(chan string, 1)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		paths <- r.URL.Path
		_, _ = io.WriteString(w, `{"content":"done"}`)
	}))
	defer server.Close()

	// The URL is not trimmed and no timeout is chosen in Go: both are left to Rust.
	res, err := c.RemoteAgentRun(ish.RemoteAgentRunRequest{Url: server.URL + "/agent///", Prompt: "run"})
	if err != nil || res.Result["content"] != "done" {
		t.Fatalf("Run = %+v, %v", res, err)
	}
	if path := <-paths; path != "/agent/run" {
		t.Fatalf("Rust sent request to %q, want /agent/run", path)
	}
}

// TestMcpTransportPreservesNonPositiveTimeout
func TestPortMcpTransportPreservesNonPositiveTimeout(t *testing.T) {
	c := open(t)
	t.Run("stdio", func(t *testing.T) {
		shell, err := exec.LookPath("sh")
		if err != nil {
			t.Skip("stdio fixture needs sh")
		}
		for _, timeout := range []float64{0, -1} {
			transport, _, err := handleOf(c)(c.McpTransportStartStdio(ish.McpTransportStartStdioRequest{
				Command: []string{shell, "-c", "read -r request && sleep 1"}, Timeout: ptr(timeout),
			}))
			if transport != nil {
				_, _ = c.McpTransportClose(ish.McpTransportCloseRequest{Handle: transport.ID})
			}
			if err == nil || !strings.Contains(err.Error(), "MCP request timed out after 1ms") {
				t.Errorf("stdio timeout %v: expected Rust timeout error, got %v", timeout, err)
			}
		}
	})
	t.Run("http", func(t *testing.T) {
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			select {
			case <-r.Context().Done():
			case <-time.After(200 * time.Millisecond):
				w.WriteHeader(http.StatusServiceUnavailable)
			}
		}))
		defer server.Close()
		for _, timeout := range []float64{0, -1} {
			transport, _, err := handleOf(c)(c.McpTransportStartHttp(ish.McpTransportStartHttpRequest{Url: server.URL, Timeout: ptr(timeout)}))
			if transport != nil {
				_, _ = c.McpTransportClose(ish.McpTransportCloseRequest{Handle: transport.ID})
			}
			if err == nil || !strings.Contains(err.Error(), "HTTP request failed:") {
				t.Errorf("HTTP timeout %v: expected Rust request timeout, got %v", timeout, err)
			}
		}
	})
}

// TestMutationMcpTransportNotifyAndClose
func TestPortMcpTransportNotifyAndClose(t *testing.T) {
	c := open(t)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		var req map[string]any
		_ = json.Unmarshal(raw, &req)
		w.Header().Set("content-type", "application/json")
		if req["id"] == nil {
			w.WriteHeader(http.StatusAccepted)
			return
		}
		var result any = map[string]any{}
		switch req["method"] {
		case "initialize":
			result = map[string]any{"protocolVersion": "2025-03-26", "capabilities": map[string]any{}, "serverInfo": map[string]any{"name": "s", "version": "1"}}
		case "tools/list":
			result = map[string]any{"tools": []any{map[string]any{"name": "echo", "description": "d", "inputSchema": map[string]any{"type": "object"}}}}
		}
		out, _ := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": req["id"], "result": result})
		_, _ = w.Write(out)
	}))
	defer srv.Close()
	tr, _, err := handleOf(c)(c.McpTransportStartHttp(ish.McpTransportStartHttpRequest{Url: srv.URL, Timeout: ptr(5.0)}))
	if err != nil {
		t.Fatal(err)
	}
	listed, err := tr.c.McpTransportCall(ish.McpTransportCallRequest{Handle: tr.ID, Action: "list_tools"})
	if err != nil {
		t.Fatal(err)
	}
	tools, _ := listed.Extra["tools"].([]any)
	first := map[string]any{}
	if len(tools) == 1 {
		first, _ = tools[0].(map[string]any)
	}
	if len(tools) != 1 || first["name"] != "echo" {
		t.Fatalf("tools=%#v", listed.Extra)
	}
	if sent, err := tr.c.McpTransportNotify(ish.McpTransportNotifyRequest{Handle: tr.ID, Method: "notifications/ping", Params: map[string]any{"a": 1}}); err != nil || !sent.Sent {
		t.Fatalf("notify=%+v err=%v", sent, err)
	}
	if closed, err := c.McpTransportClose(ish.McpTransportCloseRequest{Handle: tr.ID}); err != nil || !closed.Closed {
		t.Fatalf("close=%+v err=%v", closed, err)
	}
}

// TestMcpProtocolOmitsNilParamsForRustDefaults
func TestPortMcpProtocolOmitsNilParamsForRustDefaults(t *testing.T) {
	c := open(t)
	request, err := c.McpClientRequest(ish.McpClientRequestRequest{Id: 1, Method: ptr("tools/list")})
	if err != nil {
		t.Fatal(err)
	}
	if request.Jsonrpc != "2.0" || request.Method == nil || *request.Method != "tools/list" || fmt.Sprint(request.Id) != "1" {
		t.Fatalf("Rust did not build the JSON-RPC request: %+v", request)
	}
	if request.Params == nil || request.Params["_meta"] == nil {
		t.Fatalf("nil request params should use Rust's default object and metadata, got %#v", request.Params)
	}
	notification, err := c.McpClientNotification(ish.McpClientNotificationRequest{Method: ptr("notifications/initialized")})
	if err != nil {
		t.Fatal(err)
	}
	if notification.Jsonrpc != "2.0" || notification.Method == nil || *notification.Method != "notifications/initialized" {
		t.Fatalf("Rust did not build the JSON-RPC notification: %+v", notification)
	}
	if params, ok := notification.Params.(map[string]any); !ok || len(params) != 0 {
		t.Fatalf("nil notification params should use Rust's default empty object, got %#v", notification.Params)
	}
}

// TestCoverageMcpProtocolHelpers
func TestPortMcpProtocolHelpers(t *testing.T) {
	c := open(t)

	routed, err := c.McpClientRouteResponse(ish.McpClientRouteResponseRequest{ResponseJson: ptr(`{"jsonrpc":"2.0","id":3,"result":{"ok":true}}`)})
	if err != nil {
		t.Fatal(err)
	}
	if result, _ := routed.Result.(map[string]any); fmt.Sprint(routed.Id) != "3" || result["ok"] != true {
		t.Fatalf("routed=%+v", routed)
	}
	failed, err := c.McpClientRouteResponse(ish.McpClientRouteResponseRequest{ResponseJson: ptr(`{"jsonrpc":"2.0","id":4,"error":{"code":-32000,"message":"bad"}}`)})
	if err != nil || failed.Error == nil || *failed.Error != "bad" {
		t.Fatalf("failed=%+v err=%v", failed, err)
	}

	result := map[string]any{"tools": []any{map[string]any{"name": "a"}}, "nextCursor": "c2"}
	catalog, err := c.McpClientCatalog(ish.McpClientCatalogRequest{Result: result, Kind: "tools"})
	if err != nil {
		t.Fatal(err)
	}
	items, _ := catalog.Extra["items"].([]any)
	if len(items) != 1 || items[0].(map[string]any)["name"] != "a" {
		t.Fatalf("items=%#v", catalog.Extra)
	}
	page, err := c.McpClientCatalogPage(ish.McpClientCatalogPageRequest{Result: result, Kind: "tools"})
	if err != nil || page.NextCursor == nil || *page.NextCursor != "c2" || len(page.Items) != 1 {
		t.Fatalf("page=%+v err=%v", page, err)
	}
	if more, err := c.McpClientCatalogContinue(ish.McpClientCatalogContinueRequest{NextCursor: ptr("c2"), SeenCursors: []string{"c1"}, PagesReturned: 1}); err != nil || !more.Continue {
		t.Fatalf("more=%+v err=%v", more, err)
	}
	if _, err := c.McpClientCatalogContinue(ish.McpClientCatalogContinueRequest{NextCursor: ptr("c2"), SeenCursors: []string{"c2"}, PagesReturned: 1}); err == nil || !strings.Contains(err.Error(), "repeated pagination cursor") {
		t.Fatalf("Rust must reject repeated cursors, got %v", err)
	}
	text, err := c.McpClientToolText(ish.McpClientToolTextRequest{Result: map[string]any{"content": []any{
		map[string]any{"type": "text", "text": "hello"}, map[string]any{"type": "text", "text": "world"},
	}}})
	if err != nil || text.Text == nil || *text.Text != "hello\nworld" {
		t.Fatalf("text=%+v err=%v", text, err)
	}
	response, err := c.McpServerError(ish.McpServerErrorRequest{Id: 5, Code: ptr(int64(-32601)), Message: ptr("no such method")})
	if err != nil {
		t.Fatal(err)
	}
	errBody, _ := response.Extra["error"].(map[string]any)
	if response.Extra["jsonrpc"] != "2.0" || num(t, errBody["code"]) != -32601 || errBody["message"] != "no such method" {
		t.Fatalf("response=%#v", response.Extra)
	}
}

// ptMcpServer is the dispatch -> host callback -> complete sequence the old McpServer.HandleRequest ran.
// Rust picks the callback (callback_id) and builds every response; the host only runs the callback it is told to.
type ptMcpServer struct {
	name, version    string
	tools, resources []map[string]any
	callbacks        map[string]func(action map[string]any) (any, error)
	called           []string
}

func (s *ptMcpServer) handle(t *testing.T, c *ish.Client, request map[string]any) map[string]any {
	t.Helper()
	dispatched, err := c.McpServerDispatch(ish.McpServerDispatchRequest{
		Request: request, Tools: s.tools, Resources: s.resources, ServerName: &s.name, ServerVersion: &s.version,
	})
	if err != nil {
		t.Fatalf("mcp.server.dispatch: %v", err)
	}
	action := dispatched.Extra
	switch action["action"] {
	case "ignore":
		return nil
	case "respond":
		response, _ := action["response"].(map[string]any)
		return response
	}
	id, _ := action["callback_id"].(string)
	s.called = append(s.called, id)
	var result any
	callbackErr := errors.New("MCP callback is not registered")
	if callback := s.callbacks[id]; callback != nil {
		result, callbackErr = callback(action)
	}
	complete := ish.McpServerCompleteResultRequest{
		Id: action["id"], Result: result, Action: ptr(ptRecode[ish.McpServerCompleteResultRequestAction](t, action)),
		CallbackError: ptr(callbackErr != nil), ServerName: &s.name, ServerVersion: &s.version,
	}
	if callbackErr != nil {
		complete.CallbackErrorMessage = ptr(callbackErr.Error())
	}
	completed, err := c.McpServerCompleteResult(complete)
	if err != nil {
		t.Fatalf("mcp.server.complete_result: %v", err)
	}
	return completed.Extra
}

// TestEvalProtocolsHttpServerMetricsAndHostModelAgent (McpServer part)
func TestPortMcpServerDispatchAndCompletionAreRustOwned(t *testing.T) {
	c := open(t)
	server := &ptMcpServer{
		name: "go-test", version: "1.0.0",
		tools: []map[string]any{{
			"name": "add1", "description": "Add one",
			"inputSchema": map[string]any{"type": "object", "properties": map[string]any{"v": map[string]any{"type": "integer"}}},
		}},
		callbacks: map[string]func(map[string]any) (any, error){
			"tool:add1": func(action map[string]any) (any, error) {
				args, _ := action["arguments"].(map[string]any)
				return int64(num(t, args["v"])) + 1, nil
			},
		},
	}
	rpc := server.handle(t, c, map[string]any{
		"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": map[string]any{"name": "add1", "arguments": map[string]any{"v": 4}},
	})
	encoded, _ := json.Marshal(rpc)
	if !strings.Contains(string(encoded), "5") {
		t.Fatalf("unexpected MCP response: %s", encoded)
	}

	// The old wrapper turned a []byte callback result into {"base64","mime_type"}; Rust encodes the MCP blob.
	binary := &ptMcpServer{
		name: "go-test", version: "1.0.0",
		resources: []map[string]any{{"uri": "file://binary", "name": "binary", "mimeType": "application/octet-stream"}},
		callbacks: map[string]func(map[string]any) (any, error){
			"resource:file://binary": func(action map[string]any) (any, error) {
				return map[string]any{"base64": base64.StdEncoding.EncodeToString([]byte{0, 127, 255, 10}), "mime_type": action["mime_type"]}, nil
			},
		},
	}
	binaryResponse := binary.handle(t, c, map[string]any{
		"jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": map[string]any{"uri": "file://binary"},
	})
	result, resultOK := binaryResponse["result"].(map[string]any)
	contents, contentsOK := result["contents"].([]any)
	firstContent := map[string]any{}
	if contentsOK && len(contents) > 0 {
		firstContent, _ = contents[0].(map[string]any)
	}
	if !resultOK || !contentsOK || firstContent["blob"] != "AH//Cg==" {
		t.Fatalf("Rust did not encode MCP resource bytes: response=%v", binaryResponse)
	}

	invalid := &ptMcpServer{
		name: "go-test", version: "1.0.0", tools: []map[string]any{},
		resources: []map[string]any{{"uri": "file://invalid", "name": "invalid"}},
		callbacks: map[string]func(map[string]any) (any, error){
			"resource:file://invalid": func(map[string]any) (any, error) {
				return map[string]any{"contents": []any{map[string]any{"uri": "file://invalid", "text": 4}}}, nil
			},
		},
	}
	invalidResponse := invalid.handle(t, c, map[string]any{
		"jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": map[string]any{"uri": "file://invalid"},
	})
	invalidError, _ := invalidResponse["error"].(map[string]any)
	if invalidError == nil || num(t, invalidError["code"]) != -32603 || invalidError["message"] != "Resource read failed" {
		t.Fatalf("Rust did not normalize invalid MCP resource callback output: response=%v", invalidResponse)
	}
}

// TestMcpServerPreservesRustDefinitionOrderForDuplicateNames. Rust names one callback for a duplicated tool
// name; which Go handler sits behind that id was the old McpServer's first-wins map (not portable: no class).
func TestPortMcpServerDispatchNamesOneCallbackForDuplicateTools(t *testing.T) {
	c := open(t)
	server := &ptMcpServer{
		name: "go-order", version: "1",
		tools: []map[string]any{{"name": "same"}, {"name": "same"}},
		callbacks: map[string]func(map[string]any) (any, error){
			"tool:same": func(map[string]any) (any, error) { return "first", nil },
		},
	}
	response := server.handle(t, c, map[string]any{
		"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": map[string]any{"name": "same", "arguments": map[string]any{}},
	})
	encoded, err := json.Marshal(response)
	if err != nil {
		t.Fatal(err)
	}
	if len(server.called) != 1 || server.called[0] != "tool:same" {
		t.Fatalf("Rust should plan exactly one callback for the duplicated name, got %v", server.called)
	}
	if !strings.Contains(string(encoded), "first") || strings.Contains(string(encoded), "second") {
		t.Fatalf("MCP callback did not follow Rust's first matching descriptor: %s", encoded)
	}
}

func ptA2aRouter(t *testing.T, c *ish.Client) *rawHandle {
	t.Helper()
	router, _, err := handleOf(c)(c.A2aCreate(ish.A2aCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	return router
}

// TestA2ARouterUsesRustForMessageAndEndpointState
func TestPortA2ARouterUsesRustForMessageAndEndpointState(t *testing.T) {
	c := open(t)
	router := ptA2aRouter(t, c)
	if _, err := router.c.A2aEndpointRegister(ish.A2aEndpointRegisterRequest{Handle: router.ID, Name: "worker"}); err != nil {
		t.Fatal(err)
	}
	created, err := router.c.A2aMessageCreate(ish.A2aMessageCreateRequest{Handle: router.ID,
		Sender: ptr("caller"), Recipient: ptr("worker"), Action: ptr("query"), Payload: map[string]any{"task": "inspect"}, CorrelationId: ptr("corr-1"),
	})
	if err != nil {
		t.Fatal(err)
	}
	message := ptRecode[map[string]any](t, created.Message)
	// The old Send ran the host endpoint only when Rust answered "dispatched".
	route, err := router.c.A2aMessageRoute(ish.A2aMessageRouteRequest{Handle: router.ID, Message: message})
	if err != nil {
		t.Fatal(err)
	}
	if route.Status == nil || *route.Status != "dispatched" {
		t.Fatalf("Rust did not dispatch to the registered endpoint: %+v", route)
	}
	endpoint := func(m map[string]any) map[string]any { return map[string]any{"received": m["payload"]} }
	if result := endpoint(message); result["received"] == nil {
		t.Fatalf("unexpected result: %#v", result)
	}
	history, err := router.c.A2aHistory(ish.A2aHistoryRequest{Handle: router.ID})
	if err != nil || len(history.Messages) != 1 {
		t.Fatalf("history=%+v err=%v", history, err)
	}
	removed, err := router.c.A2aEndpointUnregister(ish.A2aEndpointUnregisterRequest{Handle: router.ID, Name: "worker"})
	if err != nil || removed.Removed == nil || !*removed.Removed {
		t.Fatalf("removed=%+v err=%v", removed, err)
	}
}

// TestCoverageA2ARouterClearDropsHistory
func TestPortA2ARouterClearDropsHistory(t *testing.T) {
	c := open(t)
	router := ptA2aRouter(t, c)
	created, err := router.c.A2aMessageCreate(ish.A2aMessageCreateRequest{Handle: router.ID,
		Sender: ptr("caller"), Recipient: ptr("nobody"), Action: ptr("ping"), Payload: map[string]any{"n": 1}, CorrelationId: ptr("corr-clear"),
	})
	if err != nil {
		t.Fatal(err)
	}
	if appended, err := router.c.A2aMessageAppend(ish.A2aMessageAppendRequest{Handle: router.ID, Message: created.Message}); err != nil || !appended.Appended {
		t.Fatalf("appended=%+v err=%v", appended, err)
	}
	history, err := router.c.A2aHistory(ish.A2aHistoryRequest{Handle: router.ID})
	if err != nil || len(history.Messages) != 1 {
		t.Fatalf("history before clear=%+v err=%v", history, err)
	}
	if stored, _ := history.Messages[0].(map[string]any); stored["correlation_id"] != "corr-clear" || stored["action"] != "ping" || stored["recipient"] != "nobody" {
		t.Fatalf("history does not hold the appended message: %+v", history.Messages[0])
	}
	if cleared, err := router.c.A2aClear(ish.A2aClearRequest{Handle: router.ID}); err != nil || !cleared.Cleared {
		t.Fatalf("cleared=%+v err=%v", cleared, err)
	}
	history, err = router.c.A2aHistory(ish.A2aHistoryRequest{Handle: router.ID})
	if err != nil || len(history.Messages) != 0 {
		t.Fatalf("history after clear=%+v err=%v", history, err)
	}
}

func ptAcpSession(t *testing.T, server *rawHandle, id int) string {
	t.Helper()
	created, err := server.c.AcpHandleRpc(ish.AcpHandleRpcRequest{Handle: server.ID, Request: ptr(fmt.Sprintf(`{"jsonrpc":"2.0","id":%d,"method":"session/create","params":{}}`, id))})
	if err != nil {
		t.Fatal(err)
	}
	if created.NeedsAgentPrompt {
		t.Fatalf("session/create must not need the agent: %+v", created)
	}
	response, _ := created.Response.(map[string]any)
	result, _ := response["result"].(map[string]any)
	sid, _ := result["sessionId"].(string)
	if sid == "" {
		t.Fatalf("no session id in %+v", created)
	}
	return sid
}

// TestACPServerUsesRustForRPCPlanningAndSessionStatus
func TestPortACPServerUsesRustForRPCPlanningAndSessionStatus(t *testing.T) {
	c := open(t)
	server, _, err := handleOf(c)(c.AcpCreate(ish.AcpCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = server.Close() })
	planned, err := server.c.AcpHandleRpc(ish.AcpHandleRpcRequest{Handle: server.ID, Request: ptr(`{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}`)})
	if err != nil {
		t.Fatal(err)
	}
	if response, _ := planned.Response.(map[string]any); planned.NeedsAgentPrompt || response["jsonrpc"] != "2.0" {
		t.Fatalf("unexpected response: %+v", planned)
	}
	sid := ptAcpSession(t, server, 2)
	status, err := server.c.AcpSessionStatus(ish.AcpSessionStatusRequest{Handle: server.ID, SessionId: &sid})
	if err != nil || status.Status == nil || *status.Status != "ready" {
		t.Fatalf("status=%+v err=%v", status, err)
	}
}

// TestCoverageACPServerPromptTurnIsCompletedByRust
func TestPortACPServerPromptTurnIsCompletedByRust(t *testing.T) {
	c := open(t)
	server, _, err := handleOf(c)(c.AcpCreate(ish.AcpCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = server.Close() })
	sid := ptAcpSession(t, server, 1)
	planned, err := server.c.AcpHandleRpc(ish.AcpHandleRpcRequest{Handle: server.ID,
		Request: ptr(fmt.Sprintf(`{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":%q,"prompt":"hello"}}`, sid)),
	})
	if err != nil {
		t.Fatal(err)
	}
	// Rust hands the host the prompt to run; the old ACPServer passed it to its runner.
	if !planned.NeedsAgentPrompt || planned.Prompt != "hello" {
		t.Fatalf("host runner saw %+v", planned)
	}
	idJSON, err := json.Marshal(planned.Id)
	if err != nil {
		t.Fatal(err)
	}
	// The old wrapper also sent the ACP handle; acp.complete_turn's request schema has no such field.
	response, err := c.AcpCompleteTurn(ish.AcpCompleteTurnRequest{
		IdJson: ptr(string(idJSON)), Response: "answer: " + planned.Prompt, SessionId: planned.SessionId,
	})
	if err != nil {
		t.Fatal(err)
	}
	if response.Jsonrpc != "2.0" || fmt.Sprint(response.Id) != "7" {
		t.Fatalf("unexpected completion %+v", response)
	}
	if response.Result.Response != "answer: hello" || response.Result.SessionId == nil || *response.Result.SessionId != sid {
		t.Fatalf("completion result %+v", response)
	}
}

// TestAgentHttpServerDelegatesHealthAndRoutePlansToRust: the Rust route and response plans of the policy facade
// (the socket itself is tested through AgentHttpServer in http_server_test.go).
func TestPortHttpHealthRouteAndResponsePlansComeFromRust(t *testing.T) {
	c := open(t)
	policy := ish.NewHttpServerPolicy(c)
	route, err := policy.PlanRoute(ish.ServerRouteRequest{Method: "GET", Target: "/health"})
	if err != nil || route.Action != "health" {
		t.Fatalf("route=%+v err=%v", route, err)
	}
	plan, err := policy.ResponsePlan(ish.ServerResponsePlanRequest{Outcome: ptr(ish.ServerResponsePlanRequestOutcome("health"))})
	if err != nil {
		t.Fatal(err)
	}
	if plan.Status != 200 {
		t.Fatalf("status=%d body=%s", plan.Status, plan.Body)
	}
	if plan.Body != `{"status":"ok"}` {
		t.Fatalf("unexpected response body: %s", plan.Body)
	}
}

// TestAgentHttpServerUsesRustApprovalResponsePlan
func TestPortHttpApprovalResponsePlanComesFromRust(t *testing.T) {
	c := open(t)
	policy := ish.NewHttpServerPolicy(c)
	route, err := policy.PlanRoute(ish.ServerRouteRequest{Method: "POST", Target: "/run", Body: ptr(`{"prompt":"write"}`)})
	if err != nil || route.Action != "run" || route.Prompt == nil || *route.Prompt != "write" {
		t.Fatalf("route=%+v err=%v", route, err)
	}
	plan, err := policy.ResponsePlan(ish.ServerResponsePlanRequest{
		Outcome: ptr(ish.ServerResponsePlanRequestOutcome("approval_required")), SnapshotId: ptr("snapshot-1"), Reason: ptr("needs review"),
		Action: map[string]any{"name": "write_file", "arguments": map[string]any{}}, PublicBaseUrl: ptr("https://agent.example"),
	})
	if err != nil {
		t.Fatal(err)
	}
	if plan.Status != http.StatusAccepted {
		t.Fatalf("status=%d body=%s", plan.Status, plan.Body)
	}
	if !strings.Contains(plan.Body, "snapshot-1") || !strings.Contains(plan.Body, "https://agent.example") {
		t.Fatalf("approval response did not include planned data: %s", plan.Body)
	}
}
