package ish

import (
	"context"
	"encoding/json"
	"errors"
	"sync"
)

// A2AMessage is a message whose identity and timestamp are assigned by Rust.
type A2AMessage map[string]any

// A2AEndpoint handles a message after Rust has accepted its route.
type A2AEndpoint func(context.Context, A2AMessage) (any, error)

// A2ARouter delegates message creation, endpoint registration, routing, and history to Rust.
type A2ARouter struct {
	client    *IshClient
	handle    string
	mu        sync.RWMutex
	endpoints map[string]A2AEndpoint
	closed    bool
}

func NewA2ARouter(client *IshClient, options map[string]any) (*A2ARouter, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	created, err := client.Invoke("a2a.create", options)
	if err != nil {
		return nil, err
	}
	handle, _ := created["handle"].(string)
	if handle == "" {
		return nil, errors.New("Rust did not return an A2A handle")
	}
	return &A2ARouter{client: client, handle: handle, endpoints: map[string]A2AEndpoint{}}, nil
}

func (r *A2ARouter) CreateMessage(sender, recipient, action string, payload any, correlationID string) (A2AMessage, error) {
	result, err := r.client.Invoke("a2a.message.create", map[string]any{
		"handle": r.handle, "sender": sender, "recipient": recipient,
		"action": action, "payload": payload, "correlation_id": correlationID,
	})
	if err != nil {
		return nil, err
	}
	message, ok := result["message"].(map[string]any)
	if !ok {
		return nil, errors.New("Rust returned an invalid A2A message")
	}
	return A2AMessage(message), nil
}

func (r *A2ARouter) RegisterEndpoint(name string, handler A2AEndpoint) error {
	if _, err := r.client.Invoke("a2a.endpoint.register", map[string]any{"handle": r.handle, "name": name}); err != nil {
		return err
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	r.endpoints[name] = handler
	return nil
}

func (r *A2ARouter) UnregisterEndpoint(name string) (bool, error) {
	result, err := r.client.Invoke("a2a.endpoint.unregister", map[string]any{"handle": r.handle, "name": name})
	if err != nil {
		return false, err
	}
	r.mu.Lock()
	delete(r.endpoints, name)
	r.mu.Unlock()
	removed, _ := result["removed"].(bool)
	return removed, nil
}

func (r *A2ARouter) AppendMessage(message A2AMessage) (bool, error) {
	result, err := r.client.Invoke("a2a.message.append", map[string]any{"handle": r.handle, "message": message})
	if err != nil {
		return false, err
	}
	appended, _ := result["appended"].(bool)
	return appended, nil
}

func (r *A2ARouter) Send(ctx context.Context, message A2AMessage) (any, error) {
	route, err := r.client.Invoke("a2a.message.route", map[string]any{"handle": r.handle, "message": message})
	if err != nil {
		return nil, err
	}
	if route["status"] != "dispatched" {
		return route, nil
	}
	recipient, _ := message["recipient"].(string)
	r.mu.RLock()
	handler := r.endpoints[recipient]
	r.mu.RUnlock()
	if handler == nil {
		return nil, errors.New("Rust routed an A2A message without a registered host callback")
	}
	return handler(ctx, message)
}

func (r *A2ARouter) History(correlationID *string, limit *uint64) ([]A2AMessage, error) {
	result, err := r.client.Invoke("a2a.history", map[string]any{"handle": r.handle, "correlation_id": correlationID, "limit": limit})
	if err != nil {
		return nil, err
	}
	items, _ := result["messages"].([]any)
	messages := make([]A2AMessage, 0, len(items))
	for _, item := range items {
		if value, ok := item.(map[string]any); ok {
			messages = append(messages, A2AMessage(value))
		}
	}
	return messages, nil
}

func (r *A2ARouter) Clear() error {
	_, err := r.client.Invoke("a2a.clear", map[string]any{"handle": r.handle})
	return err
}

func (r *A2ARouter) Close() error {
	r.mu.Lock()
	if r.closed {
		r.mu.Unlock()
		return nil
	}
	r.closed = true
	r.endpoints = nil
	r.mu.Unlock()
	_, err := r.client.Invoke("handle.close", map[string]any{"handle": r.handle})
	return err
}

// ACPAgentRunner executes a prompt requested by a Rust-planned ACP RPC.
type ACPAgentRunner func(context.Context, string) (string, error)

// ACPServer keeps JSON-RPC/session decisions in Rust and invokes the host agent callback when requested.
type ACPServer struct {
	client *IshClient
	handle string
	run    ACPAgentRunner
}

func NewACPServer(client *IshClient, run ACPAgentRunner) (*ACPServer, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	if run == nil {
		return nil, errors.New("agent runner must not be nil")
	}
	result, err := client.Invoke("acp.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	handle, _ := result["handle"].(string)
	if handle == "" {
		return nil, errors.New("Rust did not return an ACP handle")
	}
	return &ACPServer{client: client, handle: handle, run: run}, nil
}

func (s *ACPServer) HandleRPC(ctx context.Context, request string) (map[string]any, error) {
	planned, err := s.client.Invoke("acp.handle_rpc", map[string]any{"handle": s.handle, "request": request})
	if err != nil {
		return nil, err
	}
	needsAgent, _ := planned["needs_agent_prompt"].(bool)
	if !needsAgent {
		response, _ := planned["response"].(map[string]any)
		return response, nil
	}
	prompt, _ := planned["prompt"].(string)
	responseText, err := s.run(ctx, prompt)
	if err != nil {
		return nil, err
	}
	idJSON, err := json.Marshal(planned["id"])
	if err != nil {
		return nil, err
	}
	return s.client.Invoke("acp.complete_turn", map[string]any{
		"handle": s.handle, "id_json": string(idJSON), "response": responseText, "session_id": planned["session_id"],
	})
}

func (s *ACPServer) SessionStatus(sessionID string) (any, error) {
	result, err := s.client.Invoke("acp.session_status", map[string]any{"handle": s.handle, "session_id": sessionID})
	if err != nil {
		return nil, err
	}
	return result["status"], nil
}

func (s *ACPServer) Close() error {
	_, err := s.client.Invoke("handle.close", map[string]any{"handle": s.handle})
	return err
}

// ContextCompactor delegates conversation compaction to Rust.
func ContextCompactor(client *IshClient, messages []any, options map[string]any) (any, error) {
	payload := map[string]any{"messages": messages}
	for key, value := range options {
		payload[key] = value
	}
	return client.InvokeRaw("context.compact_messages", payload)
}

// ContextOffloader delegates oversized output handling to Rust.
func ContextOffloader(client *IshClient, output string, options map[string]any) (any, error) {
	payload := map[string]any{"output": output}
	for key, value := range options {
		payload[key] = value
	}
	return client.Invoke("context.offload_output", payload)
}

// ProgressiveContext exposes only Rust-generated Blackboard tools for a ContextStore.
type ProgressiveContext struct {
	context    *ContextStore
	defaultKey string
}

func NewProgressiveContext(store *ContextStore, defaultKey string) (*ProgressiveContext, error) {
	if store == nil {
		return nil, errors.New("context store must not be nil")
	}
	return &ProgressiveContext{context: store, defaultKey: defaultKey}, nil
}

func (p *ProgressiveContext) AgentTools(agentName string) ([]AgentTool, error) {
	return p.context.agentTools(agentName, p.defaultKey, true)
}

// ApprovalResumeSupport delegates approval snapshot operations to Rust.
type ApprovalResumeSupport struct {
	client            *IshClient
	persistenceHandle string
}

func NewApprovalResumeSupport(client *IshClient, persistenceHandle string) (*ApprovalResumeSupport, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	return &ApprovalResumeSupport{client: client, persistenceHandle: persistenceHandle}, nil
}

func (a *ApprovalResumeSupport) Begin(snapshotID string, options map[string]any) (map[string]any, error) {
	payload := map[string]any{"handle": a.persistenceHandle, "snapshot_id": snapshotID}
	for key, value := range options {
		payload[key] = value
	}
	return a.client.Invoke("approval.resume.begin", payload)
}

func (a *ApprovalResumeSupport) SaveProgress(snapshotID, claimToken string, expectedRevision uint64, history []any) (map[string]any, error) {
	return a.client.Invoke("approval.resume.save_progress", map[string]any{
		"handle": a.persistenceHandle, "snapshot_id": snapshotID,
		"claim_token": claimToken, "expected_revision": expectedRevision, "history": history,
	})
}

func (a *ApprovalResumeSupport) Finish(snapshotID, claimToken, status string) (map[string]any, error) {
	return a.client.Invoke("approval.resume.finish", map[string]any{
		"handle": a.persistenceHandle, "snapshot_id": snapshotID,
		"claim_token": claimToken, "status": status,
	})
}

func (a *ApprovalResumeSupport) History(history, actionResults []any, warning *string, actions []map[string]any) (map[string]any, error) {
	payload := map[string]any{"history": history, "action_results": actionResults}
	if warning != nil {
		payload["warning"] = *warning
	}
	if actions != nil {
		payload["actions"] = actions
	}
	return a.client.Invoke("approval.resume.history", payload)
}
func (a *ApprovalResumeSupport) Inspect(snapshotID string, options map[string]any) (map[string]any, error) {
	payload := map[string]any{"handle": a.persistenceHandle, "snapshot_id": snapshotID}
	for key, value := range options {
		payload[key] = value
	}
	return a.client.Invoke("approval.resume.inspect", payload)
}
func (a *ApprovalResumeSupport) Settle(snapshotID, claimToken, outcome string, details map[string]any) (map[string]any, error) {
	payload := map[string]any{"handle": a.persistenceHandle, "snapshot_id": snapshotID, "claim_token": claimToken, "outcome": outcome}
	for key, value := range details {
		payload[key] = value
	}
	return a.client.Invoke("approval.resume.settle", payload)
}
