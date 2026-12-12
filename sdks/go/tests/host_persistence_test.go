package tests

import (
	"context"
	"encoding/json"
	"errors"
	"regexp"
	"strings"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Tests of AgentRequest.Persistence: the host persistence object whose hooks Rust calls through the reserved
// __ish_host_persistence tool callback (Rust decides order, span ids, failures and the cancelled trace).

// recordingPersistence implements every hook interface and records the calls.
type recordingPersistence struct {
	mu      sync.Mutex
	calls   []ish.HostPersistenceRequest
	ctxErrs []error
	history []map[string]any
	failOn  ish.HostPersistenceRequestHook
}

func (p *recordingPersistence) record(ctx context.Context, call ish.HostPersistenceRequest) error {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.calls = append(p.calls, call)
	p.ctxErrs = append(p.ctxErrs, ctx.Err())
	if call.Hook == p.failOn {
		return errors.New("disk full")
	}
	return nil
}

func (p *recordingPersistence) StartTrace(ctx context.Context, c ish.HostPersistenceRequest) error {
	return p.record(ctx, c)
}
func (p *recordingPersistence) GetSessionHistory(ctx context.Context, c ish.HostPersistenceRequest) ([]map[string]any, error) {
	return p.history, p.record(ctx, c)
}
func (p *recordingPersistence) LogSpan(ctx context.Context, c ish.HostPersistenceRequest) error {
	return p.record(ctx, c)
}
func (p *recordingPersistence) EndTrace(ctx context.Context, c ish.HostPersistenceRequest) error {
	return p.record(ctx, c)
}
func (p *recordingPersistence) SaveSessionMessage(ctx context.Context, c ish.HostPersistenceRequest) error {
	return p.record(ctx, c)
}

func (p *recordingPersistence) hooks() []string {
	p.mu.Lock()
	defer p.mu.Unlock()
	out := []string{}
	for _, c := range p.calls {
		out = append(out, string(c.Hook))
	}
	return out
}

// endOnly implements a single hook.
type endOnly struct{ ends int }

func (e *endOnly) EndTrace(context.Context, ish.HostPersistenceRequest) error { e.ends++; return nil }

func persistenceRequest(p any) (ish.AgentRequest, *[]string) {
	var modelRequests []string
	turn := 0
	return ish.AgentRequest{
		Request: ish.AgentRunRequest{
			AgentName: ptr("keeper"), SystemPrompt: ptr("s"), UserPrompt: ptr("p"),
			TraceId: ptr("tr_go"), SessionId: ptr("sess-1"),
			History: []ish.AgentRunRequestHistoryItem{{Role: "user", Content: ptr("caller turn")}},
		},
		Tools: []ish.AgentTool{{Descriptor: objectTool("echo"), Execute: func(context.Context, map[string]any) (any, error) { return "echoed", nil }}},
		Model: func(_ context.Context, req map[string]any) (map[string]any, error) {
			raw, _ := json.Marshal(req)
			modelRequests = append(modelRequests, string(raw))
			turn++
			if turn == 1 {
				return modelReply("", toolCall("c1", "echo", map[string]any{})), nil
			}
			return modelReply("finished"), nil
		},
		Persistence: p,
	}, &modelRequests
}

func TestHostPersistenceHooksRunInRustOrderWithRustSpanIds(t *testing.T) {
	c := open(t)
	p := &recordingPersistence{history: []map[string]any{{"role": "user", "content": "earlier"}, {"role": "assistant", "content": "before"}}}
	req, modelRequests := persistenceRequest(p)
	res, err := c.Run(context.Background(), req)
	if err != nil || res.Content != "finished" {
		t.Fatalf("res=%+v err=%v", res, err)
	}
	want := []string{"start_trace", "get_session_history", "log_span", "log_span", "log_span", "end_trace",
		"save_session_message", "save_session_message", "save_session_message", "save_session_message", "save_session_message"}
	if got := p.hooks(); strings.Join(got, ",") != strings.Join(want, ",") {
		t.Fatalf("hooks=%v", got)
	}
	calls := p.calls
	if calls[0].TraceId == nil || *calls[0].TraceId != "tr_go" || *calls[0].AgentName != "keeper" || *calls[0].InputPrompt != "p" || *calls[0].StartTime < 1e9 {
		t.Fatalf("start_trace=%+v", calls[0])
	}
	if *calls[1].SessionId != "sess-1" {
		t.Fatalf("get_session_history=%+v", calls[1])
	}
	// get_session_history was used: the model saw the persisted session before the caller's history.
	first := (*modelRequests)[0]
	if i, j := strings.Index(first, "earlier"), strings.Index(first, "caller turn"); i < 0 || j < 0 || i > j {
		t.Fatalf("history order: %s", first)
	}
	span := regexp.MustCompile(`^sp_(model|tool)_tr_go_\d+_[0-9a-f]{6}$`)
	types := []string{}
	for _, s := range calls[2:5] {
		if s.SpanId == nil || !span.MatchString(*s.SpanId) {
			t.Fatalf("span id %v", s.SpanId)
		}
		types = append(types, string(*s.EntityType))
	}
	if strings.Join(types, ",") != "model,tool,model" || *calls[3].EntityName != "echo" {
		t.Fatalf("spans=%v %+v", types, calls[3])
	}
	if end := calls[5]; *end.OutputResponse != "finished" || *end.DurationMs < 0 || end.Status != nil {
		t.Fatalf("end_trace=%+v", end)
	}
	saved := calls[6:]
	if *saved[0].Role != "user" || *saved[0].Content != "caller turn" || *saved[1].Content != "p" || *saved[4].Content != "finished" {
		t.Fatalf("saved=%+v", saved)
	}
	for _, s := range saved {
		if *s.SessionId != "sess-1" {
			t.Fatalf("session=%v", *s.SessionId)
		}
	}
}

func TestHostPersistenceDeclaresOnlyImplementedHooks(t *testing.T) {
	c := open(t)
	e := &endOnly{}
	req, _ := persistenceRequest(e)
	if _, err := c.Run(context.Background(), req); err != nil || e.ends != 1 {
		t.Fatalf("ends=%d err=%v", e.ends, err)
	}
	// Rust refuses a value implementing no hook; both Persistence and Request.HostPersistence is refused before Rust runs.
	req, _ = persistenceRequest(struct{}{})
	if _, err := c.Run(context.Background(), req); err == nil || !strings.Contains(err.Error(), "declares no hooks") {
		t.Fatalf("no hooks: %v", err)
	}
	req, _ = persistenceRequest(e)
	req.Request.HostPersistence = true
	if _, err := c.Run(context.Background(), req); err == nil {
		t.Fatal("Persistence and Request.HostPersistence together must be refused")
	}
}

func TestHostPersistenceHookFailuresFollowRust(t *testing.T) {
	c := open(t)
	// start_trace and end_trace failures are ignored by Rust; the other hooks fail the run with the host's error.
	for _, hook := range []ish.HostPersistenceRequestHook{ish.HostPersistenceRequestHookStartTrace, ish.HostPersistenceRequestHookEndTrace} {
		req, _ := persistenceRequest(&recordingPersistence{failOn: hook})
		if _, err := c.Run(context.Background(), req); err != nil {
			t.Fatalf("%s: %v", hook, err)
		}
	}
	for _, hook := range []ish.HostPersistenceRequestHook{ish.HostPersistenceRequestHookGetSessionHistory, ish.HostPersistenceRequestHookLogSpan, ish.HostPersistenceRequestHookSaveSessionMessage} {
		req, _ := persistenceRequest(&recordingPersistence{failOn: hook})
		if _, err := c.Run(context.Background(), req); err == nil || !strings.Contains(err.Error(), "disk full") {
			t.Fatalf("%s: %v", hook, err)
		}
	}
	// Not combinable with a Rust persistence handle: Rust refuses.
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{Mode: ptr(ish.PersistenceCreateRequestModeMemory)})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	req, _ := persistenceRequest(&recordingPersistence{})
	req.Request.PersistenceHandle = &store.Handle
	if _, err := c.Run(context.Background(), req); err == nil || !strings.Contains(err.Error(), "persistence_handle") {
		t.Fatalf("persistence_handle: %v", err)
	}
}

func TestHostPersistenceCancelledStreamEndsTraceAsCancelled(t *testing.T) {
	c := open(t)
	p := &recordingPersistence{}
	req, _ := persistenceRequest(p)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	req.Model = func(ctx context.Context, _ map[string]any) (map[string]any, error) {
		cancel()
		<-ctx.Done()
		return nil, ctx.Err()
	}
	if _, err := c.Stream(ctx, req, func(map[string]any) error { return nil }); err == nil {
		t.Fatal("a cancelled stream must fail")
	}
	hooks := p.hooks()
	last := p.calls[len(p.calls)-1]
	if last.Hook != ish.HostPersistenceRequestHookEndTrace || last.Status == nil || *last.Status != "cancelled" || last.Error == nil {
		t.Fatalf("hooks=%v last=%+v", hooks, last)
	}
	for _, h := range hooks {
		if h == "log_span" {
			t.Fatalf("no span is logged for a cancelled stream: %v", hooks)
		}
	}
	// Hooks run with a context that is not cancelled with the run, so the trace can still be written.
	if p.ctxErrs[len(p.ctxErrs)-1] != nil {
		t.Fatalf("end_trace ctx: %v", p.ctxErrs[len(p.ctxErrs)-1])
	}
}
