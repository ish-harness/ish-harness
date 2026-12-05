package ish

import (
	"context"
	"errors"
	"fmt"
	"sync"
)

// AsyncSubagentHandler is host work scheduled after Rust accepts a launch action.
type AsyncSubagentHandler func(context.Context, string) (string, error)

// AsyncDelegationFleet adapts Rust-owned async job actions to host callbacks.
// Rust owns tool definitions, job state transitions, and user-facing messages;
// this type only registers callbacks and schedules/cancels their execution.
type AsyncDelegationFleet struct {
	client     *IshClient
	store      *AsyncJobStore
	mu         sync.Mutex
	callbacks  map[string]AsyncSubagentHandler
	tasks      map[string]context.CancelFunc
	operations sync.WaitGroup
	wg         sync.WaitGroup
	closed     bool
}

func NewAsyncDelegationFleet(client *IshClient, databasePath string) (*AsyncDelegationFleet, error) {
	store, err := NewAsyncJobStore(client, databasePath)
	if err != nil {
		return nil, err
	}
	return &AsyncDelegationFleet{
		client: client, store: store,
		callbacks: map[string]AsyncSubagentHandler{},
		tasks:     map[string]context.CancelFunc{},
	}, nil
}

// RegisterSubagent stores the host callback after Rust validates its name.
func (f *AsyncDelegationFleet) RegisterSubagent(name string, handler AsyncSubagentHandler) error {
	if handler == nil {
		return errors.New("subagent callback must not be nil")
	}
	if _, err := f.client.Invoke("async_job.format", map[string]any{
		"action": "validate_name", "subagent_name": name,
	}); err != nil {
		return err
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.closed {
		return errors.New("AsyncDelegationFleet is closed")
	}
	f.callbacks[name] = handler
	return nil
}

// GetTools returns the Rust-generated fleet tools with host callback adapters.
func (f *AsyncDelegationFleet) GetTools() ([]AgentTool, error) {
	result, err := f.client.Invoke("async_job.tool_definitions", map[string]any{})
	if err != nil {
		return nil, err
	}
	tools := toMapSlice(result["tools"])
	out := make([]AgentTool, 0, len(tools))
	for _, descriptor := range tools {
		name := asString(descriptor["name"])
		d := descriptor
		out = append(out, AgentTool{
			Name:        name,
			Description: asString(d["description"]),
			Parameters:  d["parameters"],
			Execute: func(ctx context.Context, arguments map[string]any) (any, error) {
				return f.executeTool(ctx, name, arguments)
			},
		})
	}
	return out, nil
}

func (f *AsyncDelegationFleet) executeTool(_ context.Context, name string, arguments map[string]any) (any, error) {
	f.mu.Lock()
	if f.closed {
		f.mu.Unlock()
		return nil, errors.New("AsyncDelegationFleet is closed")
	}
	f.operations.Add(1)
	names := make([]string, 0, len(f.callbacks))
	for registered := range f.callbacks {
		names = append(names, registered)
	}
	f.mu.Unlock()
	defer f.operations.Done()
	result, err := f.client.Invoke("async_jobs.tool_action", map[string]any{
		"handle": f.store.Handle, "tool_name": name, "arguments": arguments, "subagents": names,
	})
	if err != nil {
		return nil, err
	}
	switch asString(result["action"]) {
	case "launch":
		f.schedule(asyncJobMap(result["job"]))
	case "cancel":
		if cancelCallback, _ := result["cancel_callback"].(bool); cancelCallback {
			f.cancelTask(asString(asyncJobMap(result["job"])["job_id"]))
		}
	}
	return asString(result["text"]), nil
}

func (f *AsyncDelegationFleet) schedule(job map[string]any) {
	jobID := asString(job["job_id"])
	name := asString(job["subagent_name"])
	prompt := asString(job["prompt"])
	ctx, cancel := context.WithCancel(context.Background())
	f.mu.Lock()
	if f.closed {
		f.mu.Unlock()
		cancel()
		_, _ = f.store.callbackResult(jobID, "", context.Canceled, true)
		return
	}
	handler := f.callbacks[name]
	f.tasks[jobID] = cancel
	f.wg.Add(1)
	go func() {
		defer f.wg.Done()
		defer func() {
			f.mu.Lock()
			delete(f.tasks, jobID)
			f.mu.Unlock()
		}()
		var result string
		var callbackErr error
		if handler == nil {
			callbackErr = errors.New("host subagent callback is not registered")
		} else {
			func() {
				defer func() {
					if recovered := recover(); recovered != nil {
						callbackErr = fmt.Errorf("subagent callback panicked: %v", recovered)
					}
				}()
				result, callbackErr = handler(ctx, prompt)
			}()
		}
		_, _ = f.store.callbackResult(jobID, result, callbackErr, errors.Is(callbackErr, context.Canceled))
	}()
	f.mu.Unlock()
}

func (f *AsyncDelegationFleet) cancelTask(jobID string) {
	f.mu.Lock()
	cancel := f.tasks[jobID]
	f.mu.Unlock()
	if cancel != nil {
		cancel()
	}
}

// Close cancels host work and releases the Rust job-store handle.
func (f *AsyncDelegationFleet) Close() error {
	f.mu.Lock()
	if f.closed {
		f.mu.Unlock()
		return nil
	}
	f.closed = true
	f.mu.Unlock()
	f.operations.Wait()
	f.mu.Lock()
	tasks := make(map[string]context.CancelFunc, len(f.tasks))
	for id, cancel := range f.tasks {
		tasks[id] = cancel
	}
	f.mu.Unlock()
	for id, cancel := range tasks {
		_, _ = f.store.Cancel(id)
		cancel()
	}
	f.wg.Wait()
	return f.store.Close()
}
