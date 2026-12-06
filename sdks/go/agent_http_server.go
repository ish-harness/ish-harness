package ish

import (
	"context"
	"errors"
	"io"
	"net"
	"net/http"
	"strconv"
	"time"
)

// HTTPStreamWriter receives each event from a host stream callback. Rust formats
// the event record before it is written to the host HTTP response.
type HTTPStreamWriter func(any) error

// HTTPAgentAdapter contains only callbacks that must execute in the Go host.
// Route, authentication, response, and stream decisions are made by Rust.
type HTTPAgentAdapter struct {
	Run            func(context.Context, string) (any, error)
	Stream         func(context.Context, string, HTTPStreamWriter) error
	Events         func(context.Context, string, HTTPStreamWriter) error
	LookupApproval func(context.Context, string) (any, error)
	Resume         func(context.Context, string, bool, any) (any, error)
}

// AgentHttpServerOptions configures the host socket adapter. Portable defaults
// and bind constraints are returned by server.validate_bind in Rust.
type AgentHttpServerOptions struct {
	Host                  string
	Port                  int
	AuthToken             *string
	MaxBodyBytes          *int64
	RequestTimeoutSeconds *float64
	WebhookURL            string
	PublicBaseURL         string
	WebhookTimeoutSeconds *float64
}

// ApprovalRequiredError is a host callback signal that the shared HTTP response
// planner converts into the canonical 202 response.
type ApprovalRequiredError struct {
	SnapshotID string
	Reason     string
	Action     map[string]any
}

func (e *ApprovalRequiredError) Error() string { return e.Reason }

// AgentHttpServer adapts net/http to Rust-owned HTTP request and response plans.
type AgentHttpServer struct {
	client                *IshClient
	policy                *HttpServerPolicy
	agent                 HTTPAgentAdapter
	host                  string
	port                  int
	auth                  *string
	webhookURL            string
	publicBaseURL         string
	webhookTimeoutSeconds *float64
	maxBody               int64
	timeout               time.Duration
	server                *http.Server
	listener              net.Listener
}

func NewAgentHttpServer(client *IshClient, agent HTTPAgentAdapter, options AgentHttpServerOptions) (*AgentHttpServer, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	if agent.Run == nil {
		return nil, errors.New("agent run callback must not be nil")
	}
	host := options.Host
	if host == "" {
		host = "127.0.0.1"
	}
	planArgs := map[string]any{"host": host, "has_auth_token": options.AuthToken != nil}
	if options.RequestTimeoutSeconds != nil {
		planArgs["request_timeout_seconds"] = *options.RequestTimeoutSeconds
	}
	plan, err := client.Invoke("server.validate_bind", planArgs)
	if err != nil {
		return nil, err
	}
	maxBody := int64(toInt64(plan["max_body_bytes"]))
	if options.MaxBodyBytes != nil {
		maxBody = *options.MaxBodyBytes
	}
	timeoutSeconds := toFloat64(plan["request_timeout_seconds"])
	if timeoutSeconds <= 0 {
		return nil, errors.New("Rust server.validate_bind omitted request_timeout_seconds")
	}
	return &AgentHttpServer{
		client: client, policy: NewHttpServerPolicy(client), agent: agent,
		host: host, port: options.Port, auth: options.AuthToken,
		webhookURL: options.WebhookURL, publicBaseURL: options.PublicBaseURL,
		webhookTimeoutSeconds: options.WebhookTimeoutSeconds,
		maxBody:               maxBody, timeout: time.Duration(timeoutSeconds * float64(time.Second)),
	}, nil
}

// Start binds the host socket and begins serving. The returned address includes
// the actual port when Port is zero.
func (s *AgentHttpServer) Start() (net.Addr, error) {
	if s.server != nil {
		return nil, errors.New("HTTP server has already started")
	}
	listener, err := net.Listen("tcp", net.JoinHostPort(s.host, strconv.Itoa(s.port)))
	if err != nil {
		return nil, err
	}
	s.listener = listener
	s.server = &http.Server{Handler: s, ReadHeaderTimeout: s.timeout, ReadTimeout: s.timeout}
	go func(server *http.Server, bound net.Listener) { _ = server.Serve(bound) }(s.server, listener)
	return listener.Addr(), nil
}

// Close stops the host listener and active requests.
func (s *AgentHttpServer) Close(ctx context.Context) error {
	if s.server == nil {
		return nil
	}
	server := s.server
	s.server = nil
	return server.Shutdown(ctx)
}

func (s *AgentHttpServer) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	ctx, cancel := context.WithTimeout(r.Context(), s.timeout)
	defer cancel()
	contentLength := r.ContentLength
	if contentLength < 0 {
		contentLength = 0
	}
	validation, err := s.policy.ValidateRequest(r.Header.Get("Authorization"), s.auth, contentLength, s.maxBody,
		r.Header.Get("Transfer-Encoding"), r.Header.Get("Content-Length") != "")
	if err != nil {
		s.writeError(w, "server_error", err.Error())
		return
	}
	if !validation.Allowed {
		s.writeStatus(w, validation.Status, map[string]any{"error": derefString(validation.Error)})
		return
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, s.maxBody+1))
	if err != nil {
		s.writeError(w, "bad_request", err.Error())
		return
	}
	if int64(len(body)) > s.maxBody {
		decision, validationErr := s.policy.ValidateRequest(r.Header.Get("Authorization"), s.auth, int64(len(body)), s.maxBody,
			r.Header.Get("Transfer-Encoding"), r.Header.Get("Content-Length") != "")
		if validationErr != nil {
			s.writeError(w, "server_error", validationErr.Error())
		} else {
			s.writeStatus(w, decision.Status, map[string]any{"error": derefString(decision.Error)})
		}
		return
	}
	route, err := s.policy.PlanRoute(r.Method, r.URL.RequestURI(), string(body), r.Header.Get("Accept"))
	if err != nil {
		s.writeError(w, "bad_request", err.Error())
		return
	}
	s.dispatch(ctx, w, route)
}

func (s *AgentHttpServer) dispatch(ctx context.Context, w http.ResponseWriter, route HttpRoutePlan) {
	handlers := map[string]func(){
		"health": func() { s.writeOutcome(w, "health", nil) },
		"run": func() {
			result, err := s.agent.Run(ctx, derefString(route.Prompt))
			if err != nil {
				var approval *ApprovalRequiredError
				if errors.As(err, &approval) {
					s.writeApprovalRequired(w, approval)
					return
				}
				s.writeError(w, "server_error", err.Error())
				return
			}
			s.writeOutcome(w, "ok", result)
		},
		"stream": func() {
			if s.agent.Stream == nil {
				s.writeError(w, "not_configured", "Streaming is not configured")
				return
			}
			s.stream(ctx, w, route.Ndjson, func(emit HTTPStreamWriter) error {
				return s.agent.Stream(ctx, derefString(route.Prompt), emit)
			})
		},
		"events": func() {
			if s.agent.Events == nil {
				s.writeError(w, "not_configured", "Event streaming is not configured")
				return
			}
			s.stream(ctx, w, false, func(emit HTTPStreamWriter) error {
				return s.agent.Events(ctx, derefString(route.Topic), emit)
			})
		},
		"approval_lookup": func() {
			if s.agent.LookupApproval == nil {
				s.writeError(w, "not_configured", "Approval lookup is not configured")
				return
			}
			result, err := s.agent.LookupApproval(ctx, derefString(route.SnapshotID))
			if err != nil {
				s.writeError(w, "lookup_error", err.Error())
				return
			}
			s.writeOutcome(w, "ok", result)
		},
		"approval_resume": func() {
			if s.agent.Resume == nil {
				s.writeError(w, "not_configured", "Approval resume is not configured")
				return
			}
			result, err := s.agent.Resume(ctx, derefString(route.SnapshotID), route.Approved, route.Feedback)
			if err != nil {
				s.writeError(w, "resume_error", err.Error())
				return
			}
			s.writeOutcome(w, "ok", result)
		},
		"not_found": func() {
			plan, err := s.client.Invoke("server.response_plan", map[string]any{"outcome": "not_found", "path": derefString(route.Path)})
			if err != nil {
				s.writeError(w, "server_error", err.Error())
				return
			}
			s.writePlan(w, plan)
		},
	}
	handler := handlers[route.Action]
	if handler == nil {
		s.writeError(w, "server_error", "Rust returned an unsupported HTTP route action")
		return
	}
	handler()
}

func (s *AgentHttpServer) writeApprovalRequired(w http.ResponseWriter, approval *ApprovalRequiredError) {
	request := map[string]any{
		"outcome": "approval_required", "snapshot_id": approval.SnapshotID,
		"reason": approval.Reason, "action": approval.Action,
	}
	if s.publicBaseURL != "" {
		request["public_base_url"] = s.publicBaseURL
	}
	plan, err := s.client.Invoke("server.response_plan", request)
	if err != nil {
		s.writeError(w, "server_error", err.Error())
		return
	}
	if s.webhookURL != "" {
		webhook := map[string]any{
			"url": s.webhookURL, "host": s.host,
			"port":        s.listener.Addr().(*net.TCPAddr).Port,
			"snapshot_id": approval.SnapshotID, "reason": approval.Reason,
			"action": approval.Action,
		}
		if s.publicBaseURL != "" {
			webhook["public_base_url"] = s.publicBaseURL
		}
		if s.webhookTimeoutSeconds != nil {
			webhook["timeout_seconds"] = *s.webhookTimeoutSeconds
		}
		if _, err := s.client.Invoke("server.notify_webhook", webhook); err != nil {
			s.writeError(w, "server_error", err.Error())
			return
		}
	}
	s.writePlan(w, plan)
}

func (s *AgentHttpServer) stream(ctx context.Context, w http.ResponseWriter, ndjson bool, callback func(HTTPStreamWriter) error) {
	format, source := "sse", "agent"
	if ndjson {
		format, source = "ndjson", ""
	}
	plan, err := s.client.Invoke("server.stream_plan", map[string]any{"format": format})
	if err != nil {
		s.writeError(w, "server_error", err.Error())
		return
	}
	w.Header().Set("Content-Type", asString(plan["content_type"]))
	w.Header().Set("Cache-Control", asString(plan["cache_control"]))
	w.Header().Set("Connection", asString(plan["connection"]))
	w.WriteHeader(int(toInt64(plan["status"])))
	emit := func(value any) error {
		args := map[string]any{"format": format, "data": value}
		if source != "" {
			args["event_source"] = source
		}
		record, callErr := s.client.Invoke("server.stream_record", args)
		if callErr != nil {
			return callErr
		}
		_, writeErr := io.WriteString(w, asString(record["record"]))
		if flusher, ok := w.(http.Flusher); ok {
			flusher.Flush()
		}
		return writeErr
	}
	if err := callback(emit); err != nil && ctx.Err() == nil {
		return
	}
}

func (s *AgentHttpServer) writeOutcome(w http.ResponseWriter, outcome string, data any) {
	args := map[string]any{"outcome": outcome}
	if data != nil {
		args["data"] = data
	}
	plan, err := s.client.Invoke("server.response_plan", args)
	if err != nil {
		s.writeError(w, "server_error", err.Error())
		return
	}
	s.writePlan(w, plan)
}

func (s *AgentHttpServer) writeStatus(w http.ResponseWriter, status int, data any) {
	plan, err := s.client.Invoke("server.response_plan", map[string]any{"status": status, "data": data})
	if err != nil {
		s.writeError(w, "server_error", err.Error())
		return
	}
	s.writePlan(w, plan)
}

func (s *AgentHttpServer) writeError(w http.ResponseWriter, outcome, message string) {
	plan, err := s.client.Invoke("server.response_plan", map[string]any{"outcome": outcome, "error": message})
	if err != nil {
		http.Error(w, "internal server error", http.StatusInternalServerError)
		return
	}
	s.writePlan(w, plan)
}

func (s *AgentHttpServer) writePlan(w http.ResponseWriter, plan map[string]any) {
	w.Header().Set("Content-Type", asString(plan["content_type"]))
	if connection := asString(plan["connection"]); connection != "" {
		w.Header().Set("Connection", connection)
	}
	w.WriteHeader(int(toInt64(plan["status"])))
	_, _ = io.WriteString(w, asString(plan["body"]))
}

func derefString(value *string) string {
	if value == nil {
		return ""
	}
	return *value
}
