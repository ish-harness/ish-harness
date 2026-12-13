package tests

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Every call that serves host handlers has an Async form that awaits the futures its handlers return; its blocking
// form rejects a pending one with Rust's async_handler_in_sync_call.

func pending[T any](v T) *ish.Future[T] {
	return ish.Go(func() (T, error) {
		time.Sleep(20 * time.Millisecond)
		return v, nil
	})
}

func TestMcpServerAsyncHandlersAndCalls(t *testing.T) {
	s := ish.NewMcpServer(open(t), "go-async", "1")
	handler := ish.AsyncHostFunc(func(context.Context, map[string]any) *ish.Future[any] { return pending[any](5) })
	if err := s.AddTool(map[string]any{"name": "five", "inputSchema": map[string]any{"type": "object"}}, handler); err != nil {
		t.Fatal(err)
	}
	call := rpc(1, "tools/call", map[string]any{"name": "five", "arguments": map[string]any{}})
	response, err := s.HandleRequestAsync(context.Background(), call).Wait()
	if err != nil || !strings.Contains(asJSON(response), "5") {
		t.Fatalf("async: %v %v", response, err)
	}
	response, err = s.HandleRequest(context.Background(), call)
	if err != nil || !strings.Contains(asJSON(response), "pending awaitable during a blocking call") {
		t.Fatalf("a pending handler in a blocking call must be rejected: %v", response)
	}
}

func TestACPServerAsyncRunner(t *testing.T) {
	server, err := ish.NewACPServer(open(t))
	if err != nil {
		t.Fatal(err)
	}
	server.SetRunnerAsync(func(_ context.Context, prompt, _ string) *ish.Future[string] {
		return pending("answer: " + prompt)
	})
	t.Cleanup(func() { _ = server.Close() })
	created, err := server.HandleRPCAsync(context.Background(), `{"jsonrpc":"2.0","id":2,"method":"session/create","params":{}}`).Wait()
	if err != nil {
		t.Fatal(err)
	}
	sid := created["result"].(map[string]any)["sessionId"].(string)
	prompt := fmt.Sprintf(`{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":%q,"prompt":"hello"}}`, sid)
	response, err := server.HandleRPCAsync(context.Background(), prompt).Wait()
	if err != nil || !strings.Contains(asJSON(response), "answer: hello") {
		t.Fatalf("async turn: %v %v", response, err)
	}
	response, err = server.HandleRPC(context.Background(), prompt)
	if err != nil || !strings.Contains(asJSON(response), "async_handler_in_sync_call") {
		t.Fatalf("a blocking call must reject the pending runner: %v", response)
	}
}

func TestWorkflowGraphAsyncSteps(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	step := ish.AsyncStepFunc(func(context.Context, string, any) *ish.Future[any] {
		return pending[any](map[string]any{"ok": true})
	})
	run := func(id string) ish.WorkflowGraphRunRequest {
		g := ish.NewWorkflowGraphBuilder().Entry("a").AddStep("a", "first").AddEdge("a", "END").Build()
		return ish.WorkflowGraphRunRequest{Graph: g, Handle: store.Handle, WorkflowId: id, InitialState: map[string]any{}}
	}
	if _, err := c.WorkflowGraphRunHandlersAsync(context.Background(), run("async"), map[string]ish.StepHandler{"first": step}, nil).Wait(); err != nil {
		t.Fatalf("async run: %v", err)
	}
	_, err = c.WorkflowGraphRunHandlers(context.Background(), run("blocking"), map[string]ish.StepHandler{"first": step}, nil)
	if !errors.Is(err, ish.ErrAsyncHandlerInSyncCall) {
		t.Fatalf("blocking run with a pending step: %v", err)
	}
}

func TestDurableWorkflowAsyncHostStep(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	w, err := ish.NewDurableWorkflow(nil, "w-async", ish.PersistenceCreateRequest{}, store)
	if err != nil {
		t.Fatal(err)
	}
	execute := ish.AsyncExecutorFunc(func(context.Context, any) *ish.Future[any] { return pending[any]("charged") })
	out, err := w.RunHostStepAsync(context.Background(), ish.WorkflowCallbackStepRunRequest{StepName: "charge", StepKey: "charge-1"}, execute).Wait()
	if err != nil || !strings.Contains(asJSON(out), "charged") {
		t.Fatalf("async host step: %v %v", out, err)
	}
	_, err = w.RunHostStep(context.Background(), ish.WorkflowCallbackStepRunRequest{StepName: "charge", StepKey: "charge-2"}, execute)
	if !errors.Is(err, ish.ErrAsyncHandlerInSyncCall) {
		t.Fatalf("blocking host step with a pending executor: %v", err)
	}
}

func TestEventBusPollAsync(t *testing.T) {
	c := open(t)
	bus, err := ish.NewEventBus(c, ish.EventsCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer bus.Close()
	sub, err := bus.Subscribe(ish.EventsSubscribeRequest{Pattern: ptr("t.*")})
	if err != nil || sub == nil {
		t.Fatalf("subscribe: %v %v", sub, err)
	}
	wait := int64(1000)
	poll := bus.PollAsync(context.Background(), ish.EventsPollRequest{Subscription: sub, WaitMs: &wait})
	if _, err := bus.Publish(ish.EventsPublishRequest{Topic: ptr("t.x"), Payload: map[string]any{"n": 1}}); err != nil {
		t.Fatal(err)
	}
	out, err := poll.Wait()
	if err != nil || len(out.Messages) != 1 {
		t.Fatalf("poll: %+v %v", out, err)
	}
}

type asyncMemory struct{ records map[string]map[string]any }

func (m *asyncMemory) key(collection, key string) string { return collection + "/" + key }

func (m *asyncMemory) GetAsync(collection, key string) *ish.Future[map[string]any] {
	return pending(m.records[m.key(collection, key)])
}

func (m *asyncMemory) PutAsync(collection, key string, record map[string]any) *ish.Future[any] {
	m.records[m.key(collection, key)] = record
	return pending[any](nil)
}

func (m *asyncMemory) PutIfAsync(collection, key string, record map[string]any, _ *uint64) *ish.Future[bool] {
	m.records[m.key(collection, key)] = record
	return pending(true)
}

func (m *asyncMemory) DeleteAsync(collection, key string) *ish.Future[bool] {
	_, had := m.records[m.key(collection, key)]
	delete(m.records, m.key(collection, key))
	return pending(had)
}

func (m *asyncMemory) ScanAsync(collection string) *ish.Future[[]map[string]any] {
	rows := []map[string]any{}
	for k, v := range m.records {
		if strings.HasPrefix(k, collection+"/") {
			rows = append(rows, v)
		}
	}
	return pending(rows)
}

func TestAsyncStorageConnectorIsAwaited(t *testing.T) {
	c := open(t)
	store, err := c.OpenStorageConnectorAsync(context.Background(), ish.PersistenceOpenConnectorRequest{}, &asyncMemory{records: map[string]map[string]any{}})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.SaveSnapshot(ish.PersistenceSnapshotSaveRequest{SnapshotId: ptr("s"), Payload: map[string]any{"a": 1}}); err != nil {
		t.Fatal(err)
	}
	snap, err := store.GetSnapshot(ish.PersistenceSnapshotGetRequest{SnapshotId: "s"})
	if err != nil || snap == nil {
		t.Fatalf("snapshot=%+v err=%v", snap, err)
	}
}

func TestFleetAndHTTPAsyncAdapters(t *testing.T) {
	handler := ish.AsyncSubagentFunc(func(_ context.Context, prompt string) *ish.Future[string] { return pending("did " + prompt) })
	if out, err := handler.HandleSubagent(context.Background(), "x").Wait(); err != nil || out != "did x" {
		t.Fatalf("fleet adapter: %q %v", out, err)
	}
}

// The handler-table call takes a HostHandlers table, whose handlers may be asynchronous.
func TestCallWithHandlersAsync(t *testing.T) {
	c := open(t)
	handlers := ish.HostHandlers{}
	if err := handlers.Add("tool:five", ish.AsyncHostFunc(func(context.Context, map[string]any) *ish.Future[any] { return pending[any](5) })); err != nil {
		t.Fatal(err)
	}
	payload := map[string]any{
		"server_name": "go", "server_version": "1",
		"tools":   []any{map[string]any{"name": "five", "inputSchema": map[string]any{"type": "object"}}},
		"request": rpc(1, "tools/call", map[string]any{"name": "five", "arguments": map[string]any{}})}
	out, err := c.CallWithHandlersAsync(context.Background(), string(ish.CallWithHandlersRequestOperationMcpServerHandle), payload, handlers).Wait()
	if err != nil || !strings.Contains(string(out), `"text":"5"`) {
		t.Fatalf("async: %s %v", out, err)
	}
	out, err = c.CallWithHandlers(context.Background(), string(ish.CallWithHandlersRequestOperationMcpServerHandle), payload, handlers)
	if err != nil || !strings.Contains(string(out), "pending awaitable during a blocking call") {
		t.Fatalf("blocking: %s %v", out, err)
	}
}

func TestHostSubagentAsyncHandler(t *testing.T) {
	c := open(t)
	request := func() ish.AgentRequest {
		helper, err := ish.NewHostSubagent("helper", "Helps", ish.AsyncHostSubagentFunc(func(context.Context, string, *string) *ish.Future[any] {
			return pending[any]("helper:ok")
		}), nil)
		if err != nil {
			t.Fatal(err)
		}
		turn := 0
		r := ish.AgentRequest{UserPrompt: ptr("go"), ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("t", "task", map[string]any{"subagent_name": "helper", "prompt": "x"})), nil
			}
			return modelReply("done"), nil
		})}
		r.AddSubagent(helper)
		return r
	}
	out, err := c.RunAsync(context.Background(), request()).Wait()
	if err != nil || out.Content != "done" {
		t.Fatalf("async run awaits the subagent: %v %v", out, err)
	}
	_, err = c.Run(context.Background(), request())
	if !errors.Is(err, ish.ErrAsyncHandlerInSyncCall) {
		t.Fatalf("a blocking run must refuse a pending host subagent: %v", err)
	}
}
