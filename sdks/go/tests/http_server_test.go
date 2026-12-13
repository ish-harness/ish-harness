package tests

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// AgentHttpServer is a handle over the Rust HTTP server: Rust binds, reads, admits, routes, frames and times out;
// the Go adapter only answers Rust's handler calls. Every test drives a real socket on port 0.

func newServer(t *testing.T, agent ish.HTTPAgentAdapter, options ish.HttpServerOptions) *ish.AgentHttpServer {
	t.Helper()
	if options.Port == nil {
		options.Port = ptr(int64(0))
	}
	server, err := ish.NewAgentHttpServer(open(t), agent, options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _, _ = server.Stop() })
	return server
}

// startServer opens and starts a server on a free port and returns its base URL.
func startServer(t *testing.T, agent ish.HTTPAgentAdapter, options ish.HttpServerOptions) string {
	t.Helper()
	addr, err := newServer(t, agent, options).Start()
	if err != nil {
		t.Fatal(err)
	}
	if !addr.Listening || addr.Url == nil {
		t.Fatalf("start = %+v", addr)
	}
	return *addr.Url
}

func roundTrip(t *testing.T, method, url, body string, headers map[string]string) (int, string, http.Header) {
	t.Helper()
	req, _ := http.NewRequest(method, url, strings.NewReader(body))
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	data, _ := io.ReadAll(resp.Body)
	return resp.StatusCode, string(data), resp.Header
}

// rawExchange writes raw bytes and reads until the server closes the connection.
func rawExchange(t *testing.T, base, raw string) string {
	t.Helper()
	conn, err := net.Dial("tcp", strings.TrimPrefix(base, "http://"))
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := io.WriteString(conn, raw); err != nil {
		t.Fatal(err)
	}
	_ = conn.SetReadDeadline(time.Now().Add(10 * time.Second))
	data, err := io.ReadAll(conn)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

// rawHead sends only a request head (no body byte) and returns the status line Rust answered and how long it took.
func rawHead(t *testing.T, base, head string) (string, time.Duration) {
	t.Helper()
	conn, err := net.Dial("tcp", strings.TrimPrefix(base, "http://"))
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	start := time.Now()
	if _, err := io.WriteString(conn, head); err != nil {
		t.Fatal(err)
	}
	_ = conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	line, err := bufio.NewReader(conn).ReadString('\n')
	if err != nil {
		t.Fatalf("no response before the body was sent: %v", err)
	}
	return strings.TrimSpace(line), time.Since(start)
}

func echoRun(_ context.Context, prompt string) (any, error) {
	return map[string]any{"content": "echo " + prompt}, nil
}

func TestAgentHttpServerSettingsAreRustsDefaultsAndStopIsIdempotent(t *testing.T) {
	server, err := ish.NewAgentHttpServer(open(t), ish.HTTPAgentAdapter{Run: echoRun}, ish.HttpServerOptions{})
	if err != nil {
		t.Fatal(err)
	}
	if server.Handle == "" || server.Settings.Host != "127.0.0.1" || server.Settings.Port != 8000 || server.Settings.MaxBodyBytes != 1048576 {
		t.Fatalf("settings = %+v", server.Settings)
	}
	if addr, err := server.Address(); err != nil || addr.Listening {
		t.Fatalf("before start: %+v %v", addr, err)
	}
	for i := 0; i < 2; i++ {
		if out, err := server.Stop(); err != nil || !out.Stopped {
			t.Fatalf("stop %d: %+v %v", i, out, err)
		}
	}
	if _, err := ish.NewAgentHttpServer(open(t), ish.HTTPAgentAdapter{}, ish.HttpServerOptions{}); err == nil {
		t.Fatal("Rust refuses a server without run")
	}
	if _, err := ish.NewAgentHttpServer(nil, ish.HTTPAgentAdapter{Run: echoRun}, ish.HttpServerOptions{}); err == nil {
		t.Fatal("a nil client must be rejected")
	}
}

func TestAgentHttpServerStartsOnAFreePortAndStops(t *testing.T) {
	server := newServer(t, ish.HTTPAgentAdapter{Run: echoRun}, ish.HttpServerOptions{})
	started, err := server.Start()
	if err != nil || !started.Listening || started.Port == nil || *started.Port == 0 || *started.Host != "127.0.0.1" {
		t.Fatalf("start = %+v %v", started, err)
	}
	if addr, err := server.Address(); err != nil || !addr.Listening || *addr.Port != *started.Port {
		t.Fatalf("address = %+v %v", addr, err)
	}
	if code, body, _ := roundTrip(t, "GET", *started.Url+"/health", "", nil); code != 200 || body != `{"status":"ok"}` {
		t.Fatalf("health = %d %s", code, body)
	}
	first, err := server.Stop()
	if err != nil || !first.Stopped {
		t.Fatalf("stop = %+v %v", first, err)
	}
	if again, err := server.Stop(); err != nil || *again != *first {
		t.Fatalf("stop again = %+v %v, want %+v", again, err, first)
	}
	if _, err := net.DialTimeout("tcp", fmt.Sprintf("127.0.0.1:%d", *started.Port), time.Second); err == nil {
		t.Fatal("a stopped server must not accept")
	}
}

func TestAgentHttpServerRunAuthAndBodyLimit(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{Run: echoRun},
		ish.HttpServerOptions{AuthToken: ptr("secret"), MaxBodyBytes: ptr(int64(32))})
	if code, _, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"hi"}`, nil); code != 401 {
		t.Fatalf("missing token = %d", code)
	}
	// Rust orders authentication before the body limit: an unauthenticated oversized body never learns the limit.
	if code, _, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"`+strings.Repeat("x", 100)+`"}`, nil); code != 401 {
		t.Fatalf("unauthenticated oversize = %d, want Rust's 401", code)
	}
	auth := map[string]string{"Authorization": "Bearer secret"}
	if code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"hi"}`, auth); code != 200 || body != `{"content":"echo hi"}` {
		t.Fatalf("run = %d %s", code, body)
	}
	if code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"`+strings.Repeat("x", 100)+`"}`, auth); code != 413 ||
		body != `{"error":"Request body too large"}` {
		t.Fatalf("oversize = %d %s, want Rust's 413", code, body)
	}
	if code, _, _ := roundTrip(t, "POST", base+"/run", "\xff\xfe", auth); code != 400 {
		t.Fatalf("invalid UTF-8 = %d, want Rust's 400", code)
	}
}

// An unauthenticated or oversize request is refused from its head, before any body byte is read.
func TestUnauthenticatedHugeBodyIsRefusedBeforeTheBodyIsSent(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{Run: func(context.Context, string) (any, error) {
		t.Error("an unadmitted request reached the handler")
		return nil, nil
	}}, ish.HttpServerOptions{AuthToken: ptr("s3cret"), MaxBodyBytes: ptr(int64(1024))})
	status, elapsed := rawHead(t, base, "POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 104857600\r\n\r\n")
	if !strings.HasPrefix(status, "HTTP/1.1 401") || elapsed > 2*time.Second {
		t.Fatalf("want 401 at once, got %q after %v", status, elapsed)
	}
	status, _ = rawHead(t, base, "POST /run HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 104857600\r\n\r\n")
	if !strings.HasPrefix(status, "HTTP/1.1 413") {
		t.Fatalf("an authenticated oversize declaration: want 413, got %q", status)
	}
	status, _ = rawHead(t, base, "POST /elsewhere HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\nContent-Length: 10\r\n\r\n")
	if !strings.HasPrefix(status, "HTTP/1.1 404") {
		t.Fatalf("an unknown path: want 404, got %q", status)
	}
	// A chunked body has no declared length: it is measured as it is read, after authentication.
	req, _ := http.NewRequest("POST", base+"/run", io.MultiReader(strings.NewReader(strings.Repeat("x", 4096))))
	req.ContentLength = -1
	req.Header.Set("Authorization", "Bearer s3cret")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != 413 {
		t.Fatalf("an oversize chunked body: want 413, got %d", resp.StatusCode)
	}
}

func TestHeaderListsAreForwardedUnjoined(t *testing.T) {
	// Two Authorization headers: Rust takes the first, so a wrong first value is refused even if a later one is right.
	base := startServer(t, ish.HTTPAgentAdapter{Run: echoRun}, ish.HttpServerOptions{AuthToken: ptr("secret")})
	request := func(first, second string) int {
		req, _ := http.NewRequest("POST", base+"/run", strings.NewReader(`{"prompt":"p"}`))
		req.Header.Add("Authorization", first)
		req.Header.Add("Authorization", second)
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
		return resp.StatusCode
	}
	if code := request("Bearer wrong", "Bearer secret"); code != 401 {
		t.Fatalf("first header must win: %d", code)
	}
	if code := request("Bearer secret", "Bearer wrong"); code != 200 {
		t.Fatalf("first header must win: %d", code)
	}
}

func TestAgentHttpServerApprovalWithSnapshotIs202AndNotifies(t *testing.T) {
	notified := make(chan *ish.ApprovalRequiredError, 1)
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: func(context.Context, string) (any, error) {
			return nil, &ish.ApprovalRequiredError{SnapshotID: "snapshot-1", Reason: "needs review", Action: map[string]any{"name": "write_file"}}
		},
		OnApprovalRequired: func(_ context.Context, a *ish.ApprovalRequiredError) { notified <- a },
	}, ish.HttpServerOptions{PublicBaseUrl: ptr("https://agent.example")})
	code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"write"}`, nil)
	if code != http.StatusAccepted || !strings.Contains(body, `"snapshot_id":"snapshot-1"`) ||
		!strings.Contains(body, "https://agent.example/v1/approvals/snapshot-1") {
		t.Fatalf("approval = %d %s", code, body)
	}
	select {
	case a := <-notified:
		if a.SnapshotID != "snapshot-1" || a.Reason != "needs review" || a.Action["name"] != "write_file" {
			t.Fatalf("notification = %+v", a)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("OnApprovalRequired was not called")
	}
}

func TestAgentHttpServerApprovalWithoutSnapshotIs500(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{Run: func(_ context.Context, prompt string) (any, error) {
		if prompt == "error" {
			return nil, &ish.ApprovalRequiredError{Reason: "r"}
		}
		return map[string]any{"approval_required": map[string]any{"reason": "needs review", "action": map[string]any{"tool": "t"}}}, nil
	}}, ish.HttpServerOptions{})
	for _, prompt := range []string{"result", "error"} {
		code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"`+prompt+`"}`, nil)
		if code != 500 || body != `{"error":"approval request is missing snapshot_id"}` {
			t.Fatalf("%s: %d %s", prompt, code, body)
		}
	}
}

func TestAgentHttpServerHandlerErrorIsRusts500(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{Run: func(context.Context, string) (any, error) {
		return nil, errors.New("run failed")
	}}, ish.HttpServerOptions{})
	if code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"p"}`, nil); code != 500 || body != `{"error":"run failed"}` {
		t.Fatalf("failed run = %d %s", code, body)
	}
}

func TestAgentHttpServerStreamsThroughRustPullProtocol(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: echoRun,
		Stream: func(ctx context.Context, prompt string, emit ish.HTTPStreamWriter) error {
			for i := 0; i < 5; i++ {
				if err := emit(map[string]any{"text": prompt, "i": i}); err != nil {
					return err
				}
			}
			return nil
		},
		Events: func(ctx context.Context, topic string, emit ish.HTTPStreamWriter) error {
			return emit(map[string]any{"topic": topic})
		},
	}, ish.HttpServerOptions{})
	code, body, header := roundTrip(t, "GET", base+"/stream?prompt=p", "", map[string]string{"Accept": "text/event-stream"})
	if code != 200 || header.Get("Content-Type") != "text/event-stream" || strings.Count(body, "data:") != 5 {
		t.Fatalf("sse = %d %v %q", code, header, body)
	}
	if strings.Index(body, `"i":0`) > strings.Index(body, `"i":4`) {
		t.Fatalf("events out of order: %q", body)
	}
	code, body, header = roundTrip(t, "GET", base+"/stream?prompt=p&format=ndjson", "", nil)
	if code != 200 || header.Get("Content-Type") != "application/x-ndjson" || strings.Count(body, "\n") != 5 {
		t.Fatalf("ndjson = %d %v %q", code, header, body)
	}
	code, body, _ = roundTrip(t, "GET", base+"/events?topic=t1", "", nil)
	if code != 200 || !strings.Contains(body, `"topic":"t1"`) {
		t.Fatalf("events = %d %q", code, body)
	}
}

func TestAgentHttpServerProducerErrorIsRustsErrorFrame(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: echoRun,
		Stream: func(_ context.Context, _ string, emit ish.HTTPStreamWriter) error {
			if err := emit(map[string]any{"n": 1}); err != nil {
				return err
			}
			return errors.New("producer failed")
		},
	}, ish.HttpServerOptions{})
	got := rawExchange(t, base, "GET /stream?prompt=p HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
	want := "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n" +
		"data: {\"n\":1}\n\nevent: error\ndata: {\"error\":\"producer failed\"}\n\n"
	if got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func TestAgentHttpServerUnconfiguredRoutesAreRusts(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{Run: echoRun}, ish.HttpServerOptions{})
	if code, _, _ := roundTrip(t, "GET", base+"/stream?prompt=p", "", nil); code != 501 {
		t.Fatalf("stream = %d", code)
	}
	if code, body, _ := roundTrip(t, "GET", base+"/v1/approvals/s1", "", nil); code != 501 || body != `{"error":"Approval lookup is not configured"}` {
		t.Fatalf("lookup = %d %s", code, body)
	}
	// Without Events, GET /events is Rust's empty event stream: the SSE head and no frame.
	got := rawExchange(t, base, "GET /events?topic=t HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
	if got != "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n" {
		t.Fatalf("events = %q", got)
	}
	if code, body, _ := roundTrip(t, "GET", base+"/nope", "", nil); code != 404 || body != `{"error":"Path '/nope' not found"}` {
		t.Fatalf("not found = %d %s", code, body)
	}
}

func TestAgentHttpServerApprovalLookupAndResume(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{
		Run:            echoRun,
		LookupApproval: func(_ context.Context, id string) (any, error) { return map[string]any{"snapshot_id": id}, nil },
		Resume: func(_ context.Context, id string, approved bool, feedback any) (any, error) {
			if id == "again" {
				return nil, &ish.ApprovalRequiredError{SnapshotID: "s2", Reason: "again", Action: map[string]any{}}
			}
			return map[string]any{"snapshot_id": id, "approved": approved, "feedback": feedback}, nil
		},
	}, ish.HttpServerOptions{})
	if code, body, _ := roundTrip(t, "GET", base+"/v1/approvals/s1", "", nil); code != 200 || body != `{"snapshot_id":"s1"}` {
		t.Fatalf("lookup = %d %s", code, body)
	}
	code, body, _ := roundTrip(t, "POST", base+"/resume/s1", `{"approved":true,"feedback":"ok"}`, nil)
	var resumed map[string]any
	if err := json.Unmarshal([]byte(body), &resumed); code != 200 || err != nil || resumed["approved"] != true || resumed["feedback"] != "ok" {
		t.Fatalf("resume = %d %s", code, body)
	}
	// A resumed run that stops at the next approval is answered 202 like Run's.
	if code, body, _ := roundTrip(t, "POST", base+"/resume/again", `{}`, nil); code != 202 || !strings.Contains(body, `"snapshot_id":"s2"`) {
		t.Fatalf("resume needing approval: %d %s", code, body)
	}
}

// The events feed is kept alive by Rust: an idle interval is answered with a keepalive comment.
func TestEventsKeepaliveIsWrittenByRust(t *testing.T) {
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: echoRun,
		Events: func(ctx context.Context, _ string, _ ish.HTTPStreamWriter) error {
			<-ctx.Done()
			return ctx.Err()
		},
	}, ish.HttpServerOptions{KeepaliveSeconds: ptr(0.2)})
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	req, _ := http.NewRequestWithContext(ctx, "GET", base+"/events", nil)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	line, err := bufio.NewReader(resp.Body).ReadString('\n')
	if err != nil || line != ": keepalive\n" {
		t.Fatalf("want a keepalive comment, got %q (%v)", line, err)
	}
}

// A client that leaves: Rust calls __ish_cancel for its request and the running handler's context ends.
func TestClientDisconnectCancelsTheRunningHandler(t *testing.T) {
	started, cancelled := make(chan struct{}, 1), make(chan error, 1)
	base := startServer(t, ish.HTTPAgentAdapter{Run: func(ctx context.Context, _ string) (any, error) {
		started <- struct{}{}
		<-ctx.Done()
		cancelled <- ctx.Err()
		return nil, ctx.Err()
	}}, ish.HttpServerOptions{HandlerTimeoutMs: ptr(int64(0))})
	conn, err := net.Dial("tcp", strings.TrimPrefix(base, "http://"))
	if err != nil {
		t.Fatal(err)
	}
	_, _ = io.WriteString(conn, "POST /run HTTP/1.1\r\nHost: x\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"prompt\":\"slow\"}")
	select {
	case <-started:
	case <-time.After(5 * time.Second):
		t.Fatal("the handler did not start")
	}
	conn.Close()
	select {
	case err := <-cancelled:
		if err != context.Canceled {
			t.Fatalf("the handler context ended with %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("the handler was not cancelled after the client left")
	}
}

func TestAgentHttpServerStopsProducerWhenClientLeaves(t *testing.T) {
	stopped := make(chan struct{})
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: echoRun,
		Stream: func(ctx context.Context, _ string, emit ish.HTTPStreamWriter) error {
			defer close(stopped)
			for {
				if err := emit(map[string]any{"tick": 1}); err != nil {
					return err
				}
				time.Sleep(5 * time.Millisecond)
			}
		},
	}, ish.HttpServerOptions{})
	ctx, cancel := context.WithCancel(context.Background())
	req, _ := http.NewRequestWithContext(ctx, "GET", base+"/stream?prompt=p", nil)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = resp.Body.Read(make([]byte, 16))
	cancel()
	resp.Body.Close()
	select {
	case <-stopped:
	case <-time.After(5 * time.Second):
		t.Fatal("producer was not stopped after the client left")
	}
}

// An explicit HandlerTimeoutMs is a hard bound: when it is spent Rust cancels the handler and answers 504.
func TestHandlerTimeoutCancelsASlowRunAndRustAnswers504(t *testing.T) {
	observed := make(chan error, 1)
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: func(ctx context.Context, prompt string) (any, error) {
			if prompt == "slow" {
				<-ctx.Done()
				observed <- ctx.Err()
				return nil, ctx.Err()
			}
			return map[string]any{"content": "fast:" + prompt}, nil
		},
	}, ish.HttpServerOptions{HandlerTimeoutMs: ptr(int64(300))})
	if code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"quick"}`, nil); code != 200 || !strings.Contains(body, "fast:quick") {
		t.Fatalf("a request inside the bound is unaffected: %d %s", code, body)
	}
	code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"slow"}`, nil)
	select {
	case err := <-observed:
		if err != context.Canceled {
			t.Fatalf("the handler context ended with %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("the handler context was not cancelled")
	}
	if code != 504 || body != `{"error":"Request handler timed out"}` {
		t.Fatalf("a timed-out run is Rust's 504, got %d %s", code, body)
	}
	if code, body, _ = roundTrip(t, "POST", base+"/run", `{"prompt":"again"}`, nil); code != 200 || !strings.Contains(body, "fast:again") {
		t.Fatalf("the server keeps serving after a timeout: %d %s", code, body)
	}
}

func TestHandlerTimeoutEndsASlowStream(t *testing.T) {
	observed := make(chan struct{}, 1)
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: echoRun,
		Stream: func(ctx context.Context, _ string, emit ish.HTTPStreamWriter) error {
			if err := emit(map[string]any{"text": "first"}); err != nil {
				return err
			}
			<-ctx.Done()
			observed <- struct{}{}
			return ctx.Err()
		},
	}, ish.HttpServerOptions{HandlerTimeoutMs: ptr(int64(300))})
	code, body, _ := roundTrip(t, "GET", base+"/stream?prompt=p", "", nil)
	select {
	case <-observed:
	case <-time.After(5 * time.Second):
		t.Fatal("the stream context was not cancelled")
	}
	if code != 200 || !strings.Contains(body, "first") {
		t.Fatalf("the frames written before the timeout are delivered: %d %s", code, body)
	}
}

// Without HandlerTimeoutMs Rust times the request timeout itself: at the deadline it cancels the handler context (which
// carries no Deadline of its own) and answers 500 {"error":"context deadline exceeded"}, also for a Run that ignores it.
func TestDefaultHandlerContextIsBoundedByTheRequestTimeout(t *testing.T) {
	observed := make(chan struct{}, 1)
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: func(ctx context.Context, prompt string) (any, error) {
			switch prompt {
			case "slow":
				<-ctx.Done()
				observed <- struct{}{}
				return nil, ctx.Err()
			case "ignores":
				time.Sleep(1500 * time.Millisecond)
				return map[string]any{"content": "too late"}, nil
			}
			return map[string]any{"content": "fast:" + prompt}, nil
		},
	}, ish.HttpServerOptions{RequestTimeoutSeconds: ptr(0.5)})
	if code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"quick"}`, nil); code != 200 || !strings.Contains(body, "fast:quick") {
		t.Fatalf("a handler within the deadline is served: %d %s", code, body)
	}
	for _, prompt := range []string{"slow", "ignores"} {
		started := time.Now()
		code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"`+prompt+`"}`, nil)
		elapsed := time.Since(started)
		if code != 500 || body != `{"error":"context deadline exceeded"}` {
			t.Fatalf("%s: got %d %s", prompt, code, body)
		}
		if elapsed < 400*time.Millisecond || elapsed > 1300*time.Millisecond {
			t.Fatalf("%s: answered after %v, want about the 0.5 s request timeout", prompt, elapsed)
		}
	}
	select {
	case <-observed:
	case <-time.After(5 * time.Second):
		t.Fatal("Rust did not cancel the handler context at the deadline")
	}
}

// Without RequestTimeoutSeconds the handler deadline is Rust's default request timeout (15 s).
func TestDefaultHandlerDeadlineUsesRustsRequestTimeout(t *testing.T) {
	t.Parallel()
	base := startServer(t, ish.HTTPAgentAdapter{
		Run: func(ctx context.Context, _ string) (any, error) {
			if _, ok := ctx.Deadline(); ok {
				return nil, errors.New("the handler context must carry no SDK deadline")
			}
			<-ctx.Done()
			return nil, ctx.Err()
		},
	}, ish.HttpServerOptions{})
	started := time.Now()
	code, body, _ := roundTrip(t, "POST", base+"/run", `{"prompt":"x"}`, nil)
	if code != 500 || body != `{"error":"context deadline exceeded"}` {
		t.Fatalf("got %d %s", code, body)
	}
	if elapsed := time.Since(started); elapsed < 14*time.Second || elapsed > 20*time.Second {
		t.Fatalf("answered after %v, want Rust's 15 s request timeout", elapsed)
	}
}

// Stop cancels a running handler, and Rust answers its request itself.
func TestStopCancelsRunningHandlers(t *testing.T) {
	started, cancelled := make(chan struct{}, 1), make(chan struct{}, 1)
	server := newServer(t, ish.HTTPAgentAdapter{Run: func(ctx context.Context, _ string) (any, error) {
		started <- struct{}{}
		<-ctx.Done()
		cancelled <- struct{}{}
		return nil, ctx.Err()
	}}, ish.HttpServerOptions{HandlerTimeoutMs: ptr(int64(0))})
	addr, err := server.Start()
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan int, 1)
	go func() {
		resp, err := http.Post(*addr.Url+"/run", "application/json", strings.NewReader(`{"prompt":"p"}`))
		if err != nil {
			done <- 0
			return
		}
		resp.Body.Close()
		done <- resp.StatusCode
	}()
	<-started
	if out, err := server.Stop(); err != nil || !out.Stopped {
		t.Fatalf("stop = %+v %v", out, err)
	}
	select {
	case <-cancelled:
	case <-time.After(5 * time.Second):
		t.Fatal("stop did not cancel the running handler")
	}
	if code := <-done; code != 0 && code != 503 {
		t.Fatalf("the abandoned request = %d, want Rust's 503 or a closed connection", code)
	}
}

func TestAgentStreamSSEYieldsRustStreamEventFrames(t *testing.T) {
	c := open(t)
	model := func(context.Context, map[string]any) (map[string]any, error) { return modelReply("done"), nil }
	var frames []string
	ag7 := ish.NewAgent(c, ish.AgentRequest{})
	if _, err := ag7.StreamSseTo(context.Background(), defaults(c, ag7, ish.AgentRequest{ModelProvider: mapModel(model)}), ish.FrameFunc(func(frame string) error {
		frames = append(frames, frame)
		return nil
	})); err != nil || len(frames) == 0 {
		t.Fatalf("frames=%q err=%v", frames, err)
	}
	for _, frame := range frames {
		name, data, _ := strings.Cut(frame, "\n")
		var payload map[string]any
		if err := json.Unmarshal([]byte(strings.TrimPrefix(data, "data: ")), &payload); err != nil || name != "event: "+payload["event"].(string) {
			t.Fatalf("frame %q: %v", frame, err)
		}
		if _, ok := payload["data"]; !ok {
			t.Fatalf("frame %q has no data", frame)
		}
	}
}
