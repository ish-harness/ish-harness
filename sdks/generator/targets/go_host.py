"""Go emitter for the operations dispatched through ish_ffi_call_with_handlers.

Driven by crates/ish-core/schemas/host-callbacks.json (Spec.host_ops): the handler table plumbing, the typed operation
methods that take a handler table, and the McpServer / A2ARouter / ACPServer host classes. No protocol behaviour lives
here: dispatch, handler selection, completion and result encoding are Rust's.
"""

from __future__ import annotations

from spec import BANNER, pascal

HELPERS = '''\
// HostHandler serves one named host handler of an operation that dispatches to the host (see
// crates/ish-core/schemas/host-callbacks.json). args is the JSON object Rust passes; any JSON value may be returned.
// A returned error is the handler's failure: Rust decides how it is reported. When Rust fails the call because of it, the
// returned *Error carries the handler's error as Cause (errors.Is / errors.As reach it).
type HostHandler func(ctx context.Context, args map[string]any) (any, error)

// HostHandlers is the handler table of one call, keyed by the handler names Rust dispatches to.
type HostHandlers map[string]HostHandler

// Handlers is the table as the raw Handlers of a completion call (CallWithHandlers, ...): it serves every request of
// the call with the handler of its name, under the request's own context; a *Future result is settled (see settle).
func (handlers HostHandlers) Handlers() Handlers {
	return Handlers{"*": func(ctx context.Context, name, argumentsJSON string) (string, error) {
		handler := handlers[name]
		if handler == nil {
			return "", fmt.Errorf("no callback registered for tool '%s'", name)
		}
		args, err := decodeArg(argumentsJSON)
		if err != nil {
			return "", err
		}
		out, err := settled(ctx)(handler(ctx, args))
		if err != nil {
			return "", err
		}
		encoded, err := encodeJSON(out)
		if err != nil {
			return "", fmt.Errorf("handler result is not JSON serializable: %w", err)
		}
		return string(encoded), nil
	}}
}

// callHostOp runs operation op through ish_ffi_call_with_completion_handlers. The names in handlers are sent as @@FIELD@@, so Rust
// never calls the host for a name it cannot serve.
func (c *Client) callHostOp(ctx context.Context, op string, req any, handlers HostHandlers, out any) error {
	encoded, err := encodeJSON(req)
	if err != nil {
		return err
	}
	var payload map[string]any
	if err := decodeJSON(encoded, &payload); err != nil {
		return err
	}
	names := make([]string, 0, len(handlers))
	for name := range handlers {
		names = append(names, name)
	}
	payload["@@FIELD@@"] = names
	resp, err := c.CallWithHandlers(ctx, CallWithHandlersRequest{Operation: CallWithHandlersRequestOperation(op), Payload: payload}, handlers.Handlers())
	if err != nil {
		return err
	}
	data, err := encodeJSON(resp)
	if err != nil {
		return err
	}
	return decodeJSON(data, out)
}

'''


def host_method(op, rq, rs):
    pn = pascal(op)
    return (f"// {pn} calls Rust operation {op!r}; handlers serves the host handlers Rust dispatches to (ish_ffi_call_with_completion_handlers).\n"
            f"func (c *Client) {pn}(ctx context.Context, req {rq}, handlers HostHandlers) (*{rs}, error) {{\n\tvar out {rs}\n"
            f"\tif err := c.callHostOp(ctx, Op{pn}, req, handlers, &out); err != nil {{\n\t\treturn nil, err\n\t}}\n\treturn &out, nil\n}}\n")


def host_taker(op, meth, owner_type, rq, rs, assign):
    pn = pascal(op)
    return [f"// {meth} calls {op!r} with this handle; handlers serves the host handlers Rust dispatches to.",
            f"func (h *{owner_type}) {meth}(ctx context.Context, req {rq}, handlers HostHandlers) (*{rs}, error) {{",
            f"\t{assign}", f"\treturn h.c.{pn}(ctx, req, handlers)", "}", ""]


# MCP handler kinds whose []byte result is served as binary content (Rust applies the descriptor's mimeType).
MCP_BINARY_KINDS = {"resource", "template"}


def render(spec, T, typed):
    ops = spec.host_ops
    field = next(iter(ops.values()))["registered_field"]
    mcp, a2a, acp = ops["mcp.server.handle"], ops["a2a.message.send"], ops["acp.serve_rpc"]
    mrq, _ = typed["mcp.server.handle"]
    f = lambda t, p: T.fields[t][p][0]
    L = [BANNER, "", "package ish", "", "import (", '\t"context"', '\t"encoding/base64"', '\t"fmt"', '\t"io"', '\t"sync"', ")", ""]
    L += HELPERS.replace("@@FIELD@@", field).rstrip("\n").splitlines() + [""]

    # ---- McpServer ----
    tmpl = mcp["name_template"]
    stdio_read, stdio_write = ops["mcp.server.serve_stdio"]["reserved"]
    srq, _ = typed["mcp.server.serve_stdio"]
    L += ["// McpServer serves MCP over JSON-RPC. Rust parses, dispatches and completes every message; the host supplies the",
          "// tool, resource, template, prompt and completion handlers it registers here. Every handler receives the JSON object",
          "// Rust passes: a tool, template or prompt its arguments object, a resource {uri}, the completion handler {reference,",
          "// argument, context}. A []byte result of a resource or template handler is served as binary content.",
          "type McpServer struct {", "\tc        *Client", "\tmu       sync.Mutex", f"\treq      {mrq}", "\thandlers HostHandlers", "}", "",
          "// NewMcpServer creates a server. name and version are reported by initialize; empty values leave Rust's defaults.",
          "func NewMcpServer(c *Client, name, version string) *McpServer {", f"\ts := &McpServer{{c: c, handlers: HostHandlers{{}}}}",
          f"\ts.req.{f(mrq, 'server_name')} = &name", f"\ts.req.{f(mrq, 'server_version')} = &version", "\treturn s", "}", "",
          "// SetInstructions sets the instructions text returned by initialize.",
          "func (s *McpServer) SetInstructions(text string) {", "\ts.mu.Lock()", "\tdefer s.mu.Unlock()", f"\ts.req.{f(mrq, 'instructions')} = &text", "}", "",
          "// SetCatalogPageSize sets the items per tools/resources/prompts list page (Rust's default when never set).",
          "func (s *McpServer) SetCatalogPageSize(size int64) {", "\ts.mu.Lock()", "\tdefer s.mu.Unlock()", f"\ts.req.{f(mrq, 'catalog_page_size')} = &size", "}", ""]
    for kind, fld, key in mcp["kinds"]:
        m = pascal(kind)
        name_expr = '"' + tmpl.replace("{kind}", kind).replace("{key}", '"+key')
        served = "mcpBinaryHandler(handler)" if kind in MCP_BINARY_KINDS else "handler"
        L += [f"// Add{m} lists a {kind} descriptor ({key} is required) and serves it with handler. The first descriptor of a {key} wins.",
              f"func (s *McpServer) Add{m}(descriptor map[string]any, handler HostHandler) error {{",
              f'\tkey, ok := descriptor["{key}"].(string)',
              "\tif !ok || handler == nil {", f'\t\treturn &Error{{Message: "{kind} needs a string {key} and a handler"}}', "\t}",
              "\ts.mu.Lock()", "\tdefer s.mu.Unlock()", f"\ts.req.{f(mrq, fld)} = append(s.req.{f(mrq, fld)}, descriptor)",
              f"\tif _, dup := s.handlers[{name_expr}]; !dup {{", f"\t\ts.handlers[{name_expr}] = {served}", "\t}", "\treturn nil", "}", ""]
    for name in mcp["fixed"]:
        m = pascal(name)
        L += [f"// Set{m} serves the {name} handler. A nil handler removes it.", f"func (s *McpServer) Set{m}(handler HostHandler) {{", "\ts.mu.Lock()", "\tdefer s.mu.Unlock()",
              "\tif handler == nil {", f'\t\tdelete(s.handlers, "{name}")', "\t\treturn", "\t}",
              f'\ts.handlers["{name}"] = handler', "}", ""]
    b64, mime = mcp["binary"]
    L += [f"// BinaryContent wraps bytes as the binary resource result Rust encodes ({b64}, {mime}).",
          "func BinaryContent(data []byte, mimeType string) map[string]any {",
          f'\tout := map[string]any{{"{b64}": base64.StdEncoding.EncodeToString(data)}}', "\tif mimeType != \"\" {", f'\t\tout["{mime}"] = mimeType', "\t}", "\treturn out", "}", "",
          "// mcpBinaryHandler serves a []byte result of handler as binary content; other values pass unchanged.",
          "func mcpBinaryHandler(handler HostHandler) HostHandler {",
          "\treturn func(ctx context.Context, args map[string]any) (any, error) {", "\t\tvalue, err := handler(ctx, args)",
          "\t\tif data, ok := value.([]byte); ok && err == nil {", "\t\t\treturn BinaryContent(data, \"\"), nil", "\t\t}", "\t\treturn value, err", "\t}", "}", "",
          "// snapshot copies the request and the handler table under the lock.",
          f"func (s *McpServer) snapshot() ({mrq}, HostHandlers) {{",
          "\ts.mu.Lock()", "\tdefer s.mu.Unlock()", "\thandlers := make(HostHandlers, len(s.handlers))", "\tfor k, v := range s.handlers {", "\t\thandlers[k] = v", "\t}",
          "\treturn s.req, handlers", "}", "",
          "// HandleRequest handles one JSON-RPC message: a request object or a raw JSON line (Rust answers a malformed line with",
          "// a parse error). The response is nil when the message needs none (a notification).",
          "func (s *McpServer) HandleRequest(ctx context.Context, request any) (map[string]any, error) {",
          "\treq, handlers := s.snapshot()",
          f"\treq.{f(mrq, 'request')} = request", "\tout, err := s.c.McpServerHandle(ctx, req, handlers)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
          "\treturn out.Response, nil", "}", "",
          "// ServeStdio serves one JSON-RPC message per line from in, writing each response as one line to out, until in ends",
          "// (Rust's mcp.server.serve_stdio: framing, line limit and error responses are Rust's). A nil in or out is the process's",
          "// standard input or output, read and written by Rust. It returns the number of messages handled; cancelling ctx",
          "// cancels the loop in Rust.",
          "func (s *McpServer) ServeStdio(ctx context.Context, in io.Reader, out io.Writer) (int64, error) {",
          "\treq, handlers := s.snapshot()",
          f"\tstdio := {srq}{{"]
    fields = [fld for _, fld, _ in mcp["kinds"]] + ["server_name", "server_version", "instructions", "catalog_page_size"]
    width = max(len(f(srq, fld)) for fld in fields) + 1  # gofmt alignment of the composite literal
    for fld in fields:
        L.append(f"\t\t{(f(srq, fld) + ':').ljust(width)} req.{f(mrq, fld)},")
    L += ["\t}",
          "\tif in != nil {", f'\t\thandlers["{stdio_read}"] = stdioReader(in)', "\t}",
          "\tif out != nil {", f'\t\thandlers["{stdio_write}"] = stdioWriter(out)', "\t}",
          "\tresp, err := s.c.McpServerServeStdio(ctx, stdio, handlers)", "\tif err != nil {", "\t\treturn 0, err", "\t}",
          f"\treturn resp.{f(typed['mcp.server.serve_stdio'][1], 'messages')}, nil", "}", "",
          "// stdioReader serves the stdio read handler from in: the next chunk, base64-encoded (empty at end of input).",
          "func stdioReader(in io.Reader) HostHandler {",
          "\treturn func(ctx context.Context, args map[string]any) (any, error) {",
          "\t\tsize, _ := args[\"max_bytes\"].(float64)", "\t\tif size < 1 {", "\t\t\tsize = 1", "\t\t}",
          "\t\tbuf := make([]byte, int(size))", "\t\tfor {", "\t\t\tn, err := in.Read(buf)",
          "\t\t\tif n > 0 {", "\t\t\t\treturn base64.StdEncoding.EncodeToString(buf[:n]), nil", "\t\t\t}",
          "\t\t\tif err == io.EOF {", "\t\t\t\treturn \"\", nil", "\t\t\t}", "\t\t\tif err != nil {", "\t\t\t\treturn nil, err", "\t\t\t}", "\t\t}", "\t}", "}", "",
          "// stdioWriter serves the stdio write handler: writes Rust's response line to out.",
          "func stdioWriter(out io.Writer) HostHandler {",
          "\treturn func(ctx context.Context, args map[string]any) (any, error) {",
          "\t\tdata, _ := args[\"data\"].(string)", "\t\t_, err := io.WriteString(out, data)", "\t\treturn nil, err", "\t}", "}", ""]

    # ---- A2ARouter ----
    L += ["// A2AEndpoint serves messages Rust routed to its endpoint; args is the message.",
          "type A2AEndpoint = HostHandler", "",
          "// A2ARouter is an A2A message log whose endpoints are host handlers. Rust creates, routes and records messages; the",
          "// embedded handle exposes every a2a.* operation. Send routes through Rust and runs the recipient's handler.",
          "type A2ARouter struct {", "\t*A2aHandle", "\tmu        sync.RWMutex", "\tendpoints HostHandlers", "}", "",
          "// NewA2ARouter creates the Rust message log.",
          "func NewA2ARouter(c *Client, req A2aCreateRequest) (*A2ARouter, error) {", "\th, _, err := c.A2aCreateHandle(req)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
          "\treturn &A2ARouter{A2aHandle: h, endpoints: HostHandlers{}}, nil", "}", "",
          "// RegisterEndpoint registers the endpoint in Rust and serves it with handler.",
          "func (r *A2ARouter) RegisterEndpoint(name string, handler A2AEndpoint) error {", "\tif handler == nil {", '\t\treturn &Error{Message: "endpoint handler is required"}', "\t}",
          "\tif _, err := r.EndpointRegister(A2aEndpointRegisterRequest{Name: name}); err != nil {", "\t\treturn err", "\t}",
          "\tr.mu.Lock()", "\tr.endpoints[name] = handler", "\tr.mu.Unlock()", "\treturn nil", "}", "",
          "// UnregisterEndpoint removes the endpoint in Rust and drops its handler; it reports whether Rust knew the endpoint.",
          "func (r *A2ARouter) UnregisterEndpoint(name string) (bool, error) {", "\tout, err := r.EndpointUnregister(A2aEndpointUnregisterRequest{Name: name})", "\tif err != nil {", "\t\treturn false, err", "\t}",
          "\tr.mu.Lock()", "\tdelete(r.endpoints, name)", "\tr.mu.Unlock()", "\treturn out.Removed != nil && *out.Removed, nil", "}", "",
          "// CreateMessage asks Rust to build a message (identity and timestamp are Rust's) and returns it for Send.",
          "func (r *A2ARouter) CreateMessage(req A2aMessageCreateRequest) (map[string]any, error) {", "\tout, err := r.MessageCreate(req)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
          "\tencoded, err := encodeJSON(out.Message)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
          "\tvar message map[string]any", "\tif err := decodeJSON(encoded, &message); err != nil {", "\t\treturn nil, err", "\t}", "\treturn message, nil", "}", "",
          "// Send routes message through Rust. A dispatched message runs the recipient's handler; unknown_recipient and history_full",
          "// come back as the response status.",
          "func (r *A2ARouter) Send(ctx context.Context, message map[string]any) (*A2aMessageSendResponse, error) {",
          "\tr.mu.RLock()", "\thandlers := make(HostHandlers, len(r.endpoints))", "\tfor k, v := range r.endpoints {", "\t\thandlers[k] = v", "\t}", "\tr.mu.RUnlock()",
          "\treturn r.MessageSend(ctx, A2aMessageSendRequest{Message: message}, handlers)", "}", "",
          "// Request asks Rust to build a message and sends it; it returns what Send returns.",
          "func (r *A2ARouter) Request(ctx context.Context, sender, recipient, action string, payload any) (*A2aMessageSendResponse, error) {",
          "\tmessage, err := r.CreateMessage(A2aMessageCreateRequest{Sender: &sender, Recipient: &recipient, Action: &action, Payload: payload})",
          "\tif err != nil {", "\t\treturn nil, err", "\t}", "\treturn r.Send(ctx, message)", "}", "",
          "// AppendMessage appends a message to the Rust log; false when Rust refuses it.",
          "func (r *A2ARouter) AppendMessage(message map[string]any) (bool, error) {",
          "\tout, err := r.MessageAppend(A2aMessageAppendRequest{Message: message})", "\tif err != nil {", "\t\treturn false, err", "\t}",
          "\treturn out.Appended, nil", "}", "",
          "// Route records and routes a message in Rust without running a handler; it returns Rust's routing answer.",
          "func (r *A2ARouter) Route(message map[string]any) (*A2aMessageRouteResponse, error) {",
          "\treturn r.MessageRoute(A2aMessageRouteRequest{Message: message})", "}", ""]

    # ---- ACPServer ----
    fixed = acp["fixed"][0]
    L += [f"// ACPAgentRunner runs the host agent turn Rust asks for (handler {fixed!r}). sessionID is empty when Rust names no session.",
          "type ACPAgentRunner func(ctx context.Context, prompt, sessionID string) (string, error)", "",
          "// ACPServer serves ACP JSON-RPC. Rust plans every message and completes prompt turns; run is called only when Rust",
          "// asks for an agent turn. The embedded handle exposes every acp.* operation.",
          "type ACPServer struct {", "\t*AcpHandle", "\thandlers HostHandlers", "}", "",
          "// AsyncACPAgentRunner is the asynchronous form of ACPAgentRunner: HandleRPCAsync awaits its future, HandleRPC rejects",
          "// it while still pending (see settle).",
          "type AsyncACPAgentRunner func(ctx context.Context, prompt, sessionID string) *Future[string]", "",
          "// NewACPServer creates the Rust ACP manager.",
          "func NewACPServer(c *Client, run ACPAgentRunner) (*ACPServer, error) {", "\tif run == nil {", '\t\treturn nil, &Error{Message: "agent runner is required"}', "\t}",
          "\treturn newACPServer(c, func(ctx context.Context, prompt, session string) (any, error) { return run(ctx, prompt, session) })", "}", "",
          "// NewACPServerAsync creates the Rust ACP manager with an asynchronous agent runner.",
          "func NewACPServerAsync(c *Client, run AsyncACPAgentRunner) (*ACPServer, error) {", "\tif run == nil {", '\t\treturn nil, &Error{Message: "agent runner is required"}', "\t}",
          "\treturn newACPServer(c, func(ctx context.Context, prompt, session string) (any, error) { return run(ctx, prompt, session), nil })", "}", "",
          "func newACPServer(c *Client, run func(ctx context.Context, prompt, session string) (any, error)) (*ACPServer, error) {",
          "\th, _, err := c.AcpCreateHandle(AcpCreateRequest{})", "\tif err != nil {", "\t\treturn nil, err", "\t}",
          f'\treturn &ACPServer{{AcpHandle: h, handlers: HostHandlers{{"{fixed}": func(ctx context.Context, args map[string]any) (any, error) {{',
          '\t\tprompt, _ := args["prompt"].(string)', '\t\tsession, _ := args["session_id"].(string)', "\t\treturn run(ctx, prompt, session)", "\t}}}, nil", "}", "",
          "// HandleRPC handles one ACP JSON-RPC request line and returns Rust's JSON-RPC response.",
          "func (s *ACPServer) HandleRPC(ctx context.Context, request string) (map[string]any, error) {",
          "\tout, err := s.ServeRpc(ctx, AcpServeRpcRequest{Request: request}, s.handlers)", "\tif err != nil {", "\t\treturn nil, err", "\t}",
          "\tresponse, _ := out.Response.(map[string]any)", "\treturn response, nil", "}", ""]
    return "\n".join(L)
