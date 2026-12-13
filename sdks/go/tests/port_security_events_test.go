package tests

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Ports of the EventBus, mailbox, Metrics, SecretMasker, guardrail, OTel, trace-context, plan, prompt, AGUI,
// decisions and native-helper assertions in sdks/go/{ish,ops_coverage_security,ops_coverage_eval_events,
// ops_mutation_security}_test.go. See sdks/generator/TEST_PORT_LEDGER.md.

func ptEventBus(t *testing.T, c *ish.Client, req ish.EventsCreateRequest) *rawHandle {
	t.Helper()
	bus, _, err := handleOf(c)(c.EventsCreate(req))
	if err != nil {
		t.Fatalf("events.create failed: %v", err)
	}
	t.Cleanup(func() { _ = bus.Close() })
	return bus
}

// TestEventBusUsesRustOperations
func TestPortEventBusUsesRustOperations(t *testing.T) {
	c := open(t)
	if _, err := c.EventsCreate(ish.EventsCreateRequest{DiagnosticCapacity: ptr(int64(-1))}); err == nil || !strings.Contains(err.Error(), "diagnostic_capacity must be a positive integer") {
		t.Fatalf("invalid diagnostic capacity was not rejected by Rust: %v", err)
	}
	if _, err := c.EventsCreate(ish.EventsCreateRequest{DiagnosticCapacity: ptr(int64(0))}); err == nil || !strings.Contains(err.Error(), "diagnostic_capacity must be at least 1") {
		t.Fatalf("explicit zero diagnostic capacity was not rejected by Rust: %v", err)
	}
	bus := ptEventBus(t, c, ish.EventsCreateRequest{DiagnosticCapacity: ptr(int64(2))})

	subscribed, err := c.EventsSubscribe(ish.EventsSubscribeRequest{Handle: bus.ID, Pattern: ptr("events.*")})
	if err != nil || subscribed.Subscription == nil || *subscribed.Subscription == "" {
		t.Fatalf("Subscribe failed: %+v %v", subscribed, err)
	}
	if _, err := c.EventsPublish(ish.EventsPublishRequest{Handle: bus.ID, Topic: ptr("events.ok"), Payload: map[string]any{"value": 1}}); err != nil {
		t.Fatalf("Publish failed: %v", err)
	}
	// Stronger than the old test, which only required Poll not to fail.
	polled, err := c.EventsPoll(ish.EventsPollRequest{Subscription: subscribed.Subscription, Limit: ptr(int64(10))})
	if err != nil || len(polled.Messages) != 1 || polled.Messages[0] != `{"value":1}` {
		t.Fatalf("Poll failed: %+v %v", polled, err)
	}
	if _, err := c.EventsHistory(ish.EventsHistoryRequest{Handle: bus.ID}); err != nil {
		t.Fatalf("History failed: %v", err)
	}
	if res, err := c.EventsUnsubscribe(ish.EventsUnsubscribeRequest{Subscription: subscribed.Subscription}); err != nil || !res.Unsubscribed {
		t.Fatalf("Unsubscribe failed: %+v %v", res, err)
	}
	if _, err := bus.c.EventsClearFailures(ish.EventsClearFailuresRequest{Handle: bus.ID}); err != nil {
		t.Fatalf("ClearDeliveryFailures failed: %v", err)
	}
}

// TestCoverageEventBusToolActionFailuresAndClearHistory
func TestPortEventBusToolActionFailuresAndClearHistory(t *testing.T) {
	c := open(t)
	bus := ptEventBus(t, c, ish.EventsCreateRequest{})
	action, err := bus.c.EventsToolAction(ish.EventsToolActionRequest{Handle: bus.ID, Name: "publish_event", Arguments: map[string]any{"topic": "task.done", "message": "ok"}})
	if err != nil || action.Text != "Published to task.done" {
		t.Fatalf("tool text=%+v err=%v", action, err)
	}
	history, err := c.EventsHistory(ish.EventsHistoryRequest{Handle: bus.ID})
	if err != nil || len(history.Events) != 1 || history.Events[0].Topic == nil || *history.Events[0].Topic != "task.done" {
		t.Fatalf("history=%+v err=%v", history, err)
	}
	failures, err := bus.c.EventsFailures(ish.EventsFailuresRequest{Handle: bus.ID})
	if err != nil || len(failures.Failures) != 0 {
		t.Fatalf("failures=%+v err=%v", failures, err)
	}
	if _, err := c.EventsClearHistory(ish.EventsClearHistoryRequest{Handle: bus.ID}); err != nil {
		t.Fatal(err)
	}
	if history, err = c.EventsHistory(ish.EventsHistoryRequest{Handle: bus.ID}); err != nil || len(history.Events) != 0 {
		t.Fatalf("history after clear=%+v err=%v", history, err)
	}
}

// TestMutationEventsPublishAndMailboxSend
func TestPortEventsPublishAndMailboxSend(t *testing.T) {
	c := open(t)
	bus := ptEventBus(t, c, ish.EventsCreateRequest{})
	str := func(p *string) string {
		if p == nil {
			return "<nil>"
		}
		return *p
	}
	published, err := c.EventsPublish(ish.EventsPublishRequest{Handle: bus.ID, Topic: ptr("a.b"), Payload: map[string]any{"n": 1}, Source: ptr("src")})
	if err != nil {
		t.Fatal(err)
	}
	evt := published.Event
	if str(evt.Topic) != "a.b" || str(evt.Source) != "src" || evt.Payload != `{"n":1}` ||
		str(evt.EventId) != "evt_1" || evt.Timestamp == nil || *evt.Timestamp < 1_000_000 {
		t.Fatalf("event=%+v", evt)
	}
	batch, err := c.EventsPublishBatch(ish.EventsPublishBatchRequest{
		Handle: bus.ID, Source: ptr("s2"),
		Events: []ish.EventsPublishBatchRequestEventsItem{{Topic: ptr("x.y"), Payload: 1}, {Topic: ptr("x.z"), Payload: "p"}},
	})
	if err != nil || len(batch.Events) != 2 {
		t.Fatalf("batch=%+v err=%v", batch, err)
	}
	b := batch.Events
	if str(b[0].Topic) != "x.y" || b[0].Payload != "1" || str(b[1].Topic) != "x.z" || b[1].Payload != `"p"` || str(b[1].Source) != "s2" ||
		str(b[0].EventId) != "evt_2" || str(b[1].EventId) != "evt_3" {
		t.Fatalf("batch=%+v", b)
	}

	mb, _, err := handleOf(c)(c.EventsMailboxCreate(ish.EventsMailboxCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	defer mb.Close()
	if sent, err := c.EventsMailboxSend(ish.EventsMailboxSendRequest{Handle: mb.ID, Topic: ptr("t"), Payload: map[string]any{"a": 1}}); err != nil || sent.Sequence != 1 {
		t.Fatalf("seq=%+v err=%v", sent, err)
	}
	if sent, err := c.EventsMailboxSend(ish.EventsMailboxSendRequest{Handle: mb.ID, Topic: ptr("t"), Payload: map[string]any{"a": 2}}); err != nil || sent.Sequence != 2 {
		t.Fatalf("seq=%+v err=%v", sent, err)
	}
}

// TestCoverageDurableMailboxLifecycle
func TestPortDurableMailboxLifecycle(t *testing.T) {
	c := open(t)
	mailbox, _, err := handleOf(c)(c.EventsDurableMailboxOpen(ish.EventsDurableMailboxOpenRequest{Path: filepath.Join(t.TempDir(), "mailbox.sqlite")}))
	if err != nil {
		t.Fatal(err)
	}
	first, err := mailbox.c.EventsDurableMailboxSend(ish.EventsDurableMailboxSendRequest{Handle: mailbox.ID, Topic: "topic.a", Payload: map[string]any{"n": 1}})
	if err != nil {
		t.Fatal(err)
	}
	second, err := mailbox.c.EventsDurableMailboxSend(ish.EventsDurableMailboxSendRequest{Handle: mailbox.ID, Topic: "topic.b", Payload: map[string]any{"n": 2}})
	if err != nil || second.Sequence != first.Sequence+1 {
		t.Fatalf("sequences %+v %+v err=%v", first, second, err)
	}
	stats, err := mailbox.c.EventsDurableMailboxStats(ish.EventsDurableMailboxStatsRequest{Handle: mailbox.ID})
	if err != nil || stats.Len != 2 {
		t.Fatalf("stats=%+v err=%v", stats, err)
	}
	claimed, err := mailbox.c.EventsDurableMailboxClaim(ish.EventsDurableMailboxClaimRequest{Handle: mailbox.ID, LeaseSeconds: ptr(30.0)})
	if err != nil || claimed.Claim == nil {
		t.Fatalf("claim=%+v err=%v", claimed, err)
	}
	message := claimed.Claim.Message
	if message.Topic != "topic.a" || message.Seq != first.Sequence {
		t.Fatalf("claimed message=%+v", message)
	}
	if acked, err := mailbox.c.EventsDurableMailboxAck(ish.EventsDurableMailboxAckRequest{Handle: mailbox.ID, Seq: first.Sequence, LeaseToken: "wrong-token"}); err != nil || acked.Acknowledged {
		t.Fatalf("wrong lease token acked=%+v err=%v", acked, err)
	}
	if acked, err := mailbox.c.EventsDurableMailboxAck(ish.EventsDurableMailboxAckRequest{Handle: mailbox.ID, Seq: first.Sequence, LeaseToken: claimed.Claim.LeaseToken}); err != nil || !acked.Acknowledged {
		t.Fatalf("acked=%+v err=%v", acked, err)
	}
	popped, err := mailbox.c.EventsDurableMailboxPop(ish.EventsDurableMailboxPopRequest{Handle: mailbox.ID})
	if err != nil || popped.Message == nil || popped.Message["topic"] != "topic.b" {
		t.Fatalf("popped=%+v err=%v", popped, err)
	}
	if empty, err := mailbox.c.EventsDurableMailboxPop(ish.EventsDurableMailboxPopRequest{Handle: mailbox.ID}); err != nil || empty.Message != nil {
		t.Fatalf("mailbox should be empty: %+v err=%v", empty, err)
	}
	// The old DurableMailbox.Close called events.durable_mailbox.close (not handle.close).
	if closed, err := c.EventsDurableMailboxClose(ish.EventsDurableMailboxCloseRequest{Handle: mailbox.ID}); err != nil || !closed.Closed {
		t.Fatalf("close=%+v err=%v", closed, err)
	}
	if _, err := mailbox.c.EventsDurableMailboxStats(ish.EventsDurableMailboxStatsRequest{Handle: mailbox.ID}); err == nil {
		t.Fatal("closed mailbox handle must be rejected by Rust")
	}
}

// TestMutationMetricsVoidRecordersReachRust + the Metrics part of TestEvalProtocolsHttpServerMetricsAndHostModelAgent.
func TestPortMetricsRecordersReachRust(t *testing.T) {
	c := open(t)
	m, _, err := handleOf(c)(c.MetricsCreate(ish.MetricsCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	defer m.Close()
	if _, err := m.c.MetricsRecordCall(ish.MetricsRecordCallRequest{Handle: m.ID, EntityType: ptr("model"), DurationMs: ptr(12.0)}); err != nil {
		t.Fatal(err)
	}
	if snap, err := m.c.MetricsSnapshot(ish.MetricsSnapshotRequest{Handle: m.ID}); err != nil || num(t, snap.Calls["model"]) != 1 {
		t.Fatalf("Metrics.Snapshot unexpected: %+v err=%v", snap, err)
	}
	if res, err := m.c.MetricsRecordError(ish.MetricsRecordErrorRequest{Handle: m.ID}); err != nil || !res.Recorded {
		t.Fatalf("record_error=%+v err=%v", res, err)
	}
	if res, err := m.c.MetricsOnLifecycle(ish.MetricsOnLifecycleRequest{Handle: m.ID, Request: map[string]any{"event": "x"}}); err != nil || !res.Recorded {
		t.Fatalf("on_lifecycle=%+v err=%v", res, err)
	}
	snap, err := m.c.MetricsSnapshot(ish.MetricsSnapshotRequest{Handle: m.ID})
	if err != nil || snap.Errors != 1 || num(t, snap.Calls["model"]) != 1 {
		t.Fatalf("snapshot=%+v err=%v", snap, err)
	}
}

// TestCoverageGuardrailCreateAndCheck
func TestPortGuardrailCreateAndCheck(t *testing.T) {
	c := open(t)
	checker, _, err := handleOf(c)(c.GuardrailCreate(ish.GuardrailCreateRequest{DeniedCommands: []string{"rm -rf"}, BlockedKeywords: []string{"classified"}}))
	if err != nil {
		t.Fatal(err)
	}
	defer checker.Close()
	res, err := checker.c.GuardrailCheck(ish.GuardrailCheckRequest{Handle: checker.ID, Payload: "please run rm -rf /"})
	if err != nil || res.Violation == nil || res.Violation.Type != "PermissionError" || !strings.Contains(res.Violation.Message, "rm -rf") {
		t.Fatalf("command violation=%+v err=%v", res, err)
	}
	res, err = checker.c.GuardrailCheck(ish.GuardrailCheckRequest{Handle: checker.ID, Payload: "this is classified"})
	if err != nil || res.Violation == nil || res.Violation.Type != "ValueError" {
		t.Fatalf("keyword violation=%+v err=%v", res, err)
	}
	res, err = checker.c.GuardrailCheck(ish.GuardrailCheckRequest{Handle: checker.ID, Payload: "list the files"})
	if err != nil || res.Violation != nil {
		t.Fatalf("benign payload violation=%+v err=%v", res, err)
	}
}

// TestCoverageSecretMaskerRustOwnsMaskUnmaskAndRevoke
func TestPortSecretMaskerRustOwnsMaskUnmaskAndRevoke(t *testing.T) {
	c := open(t)
	masker, _, err := handleOf(c)(c.SecurityMaskerCreate(ish.SecurityMaskerCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	defer masker.Close()
	registered, err := masker.c.SecurityMaskerRegister(ish.SecurityMaskerRegisterRequest{Handle: masker.ID, Secret: ptr("hunter2-secret")})
	if err != nil {
		t.Fatal(err)
	}
	token := registered.Reference
	masked, err := masker.c.SecurityMaskerMask(ish.SecurityMaskerMaskRequest{Handle: masker.ID, Text: ptr("pw is hunter2-secret ok")})
	if err != nil || masked.Text != "pw is "+token+" ok" {
		t.Fatalf("masked=%+v token=%q err=%v", masked, token, err)
	}
	unmasked, err := masker.c.SecurityMaskerUnmask(ish.SecurityMaskerUnmaskRequest{Handle: masker.ID, Text: ptr("use " + token)})
	if err != nil || unmasked.Text != "use hunter2-secret" {
		t.Fatalf("unmasked=%+v err=%v", unmasked, err)
	}

	capability, err := masker.c.SecurityMaskerRegisterCapability(ish.SecurityMaskerRegisterCapabilityRequest{Handle: masker.ID,
		Secret: ptr("cap-secret-value"), CallingPrincipal: ptr("agent-a"),
		AllowedTargets: []string{"deploy"}, AllowedArgumentPaths: []string{"payload.token"},
	})
	if err != nil || capability.Reference == "" {
		t.Fatalf("capability=%+v err=%v", capability, err)
	}
	nestedReq := func(key, principal string) ish.SecurityMaskerUnmaskNestedRequest {
		return ish.SecurityMaskerUnmaskNestedRequest{Handle: masker.ID,
			Value: map[string]any{key: capability.Reference}, Principal: ptr(principal),
			TargetTool: ptr("deploy"), ArgumentPath: ptr("payload"), FailClosed: ptr(true),
		}
	}
	raw, err := masker.c.SecurityMaskerUnmaskNested(nestedReq("token", "agent-a"))
	if err != nil {
		t.Fatal(err)
	}
	var nested map[string]any
	if err := json.Unmarshal(*raw, &nested); err != nil || nested["token"] != "cap-secret-value" {
		t.Fatalf("nested=%s err=%v", *raw, err)
	}
	if _, err := masker.c.SecurityMaskerUnmaskNested(nestedReq("token", "agent-b")); err == nil || !strings.Contains(err.Error(), "not authorized") {
		t.Fatalf("Rust must reject an unauthorized principal, got %v", err)
	}
	if _, err := masker.c.SecurityMaskerUnmaskNested(nestedReq("other", "agent-a")); err == nil {
		t.Fatal("Rust must reject a disallowed argument path")
	}

	if valid, err := masker.c.SecurityMaskerValid(ish.SecurityMaskerValidRequest{Handle: masker.ID, Token: &token}); err != nil || !valid.Valid {
		t.Fatalf("valid=%+v err=%v", valid, err)
	}
	if revoked, err := masker.c.SecurityMaskerRevoke(ish.SecurityMaskerRevokeRequest{Handle: masker.ID, Token: &token}); err != nil || !revoked.Revoked {
		t.Fatalf("revoked=%+v err=%v", revoked, err)
	}
	if valid, err := masker.c.SecurityMaskerValid(ish.SecurityMaskerValidRequest{Handle: masker.ID, Token: &token}); err != nil || valid.Valid {
		t.Fatalf("valid after revoke=%+v err=%v", valid, err)
	}
	if revoked, err := masker.c.SecurityMaskerRevoke(ish.SecurityMaskerRevokeRequest{Handle: masker.ID, Token: ptr("[SECRET:ffffff]")}); err != nil || revoked.Revoked {
		t.Fatalf("unknown token revoked=%+v err=%v", revoked, err)
	}
}

// TestCoverageSecurityClientSanitize
func TestPortSecuritySanitize(t *testing.T) {
	c := open(t)
	out, err := c.SecuritySanitize(ish.SecuritySanitizeRequest{
		Payload: ptr("mail bob@example.com key sk-abcdefghijklmnopqrstuvwxyz123456"), MaskPii: ptr(true), MaskSecrets: ptr(true),
	})
	if err != nil || out.Sanitized != "mail [REDACTED_EMAIL] key [REDACTED_KEY]" {
		t.Fatalf("sanitized=%+v err=%v", out, err)
	}
	out, err = c.SecuritySanitize(ish.SecuritySanitizeRequest{Payload: ptr("mail bob@example.com"), MaskPii: ptr(false), MaskSecrets: ptr(false)})
	if err != nil || out.Sanitized != "mail bob@example.com" {
		t.Fatalf("passthrough=%+v err=%v", out, err)
	}
}

// TestMutationSecurityCheckDomainReturnsRustVerdict
func TestPortSecurityCheckDomainReturnsRustVerdict(t *testing.T) {
	c := open(t)
	if ok, err := c.SecurityCheckDomain(ish.SecurityCheckDomainRequest{Url: ptr("https://example.com/x"), AllowedDomains: []string{"example.com"}, DefaultAllow: ptr(false)}); err != nil || !ok.Allowed {
		t.Fatalf("allowed domain: ok=%+v err=%v", ok, err)
	}
	if ok, err := c.SecurityCheckDomain(ish.SecurityCheckDomainRequest{Url: ptr("https://evil.com/x"), AllowedDomains: []string{"example.com"}, DefaultAllow: ptr(true)}); err != nil || ok.Allowed {
		t.Fatalf("blocked domain: ok=%+v err=%v", ok, err)
	}
}

// TestCoverageNativeHelpers
func TestPortNativeHelpers(t *testing.T) {
	c := open(t)

	id, err := c.IdGenerate(ish.IdGenerateRequest{Prefix: ptr("job_"), HexChars: ptr(int64(8))})
	if err != nil || len(id.Id) != len("job_")+8 || !strings.HasPrefix(id.Id, "job_") {
		t.Fatalf("id=%+v err=%v", id, err)
	}
	info, err := c.CryptoInfo(ish.CryptoInfoRequest{})
	if err != nil || info.Backend == "" {
		t.Fatalf("crypto info=%+v err=%v", info, err)
	}
	if ok, err := c.ModelSupportsTemperature(ish.ModelSupportsTemperatureRequest{Model: "gpt-4o"}); err != nil || !ok.Supported {
		t.Fatalf("gpt-4o temperature=%+v err=%v", ok, err)
	}
	if ok, err := c.ModelSupportsTemperature(ish.ModelSupportsTemperatureRequest{Model: "o1"}); err != nil || ok.Supported {
		t.Fatalf("o1 temperature=%+v err=%v", ok, err)
	}

	// NewModelCascade sent each AgentModel as {"provider":..., "name":...} to model.cascade.normalize.
	cascade, err := c.ModelCascadeNormalize(ish.ModelCascadeNormalizeRequest{Providers: []map[string]any{
		{"provider": "openai", "name": "gpt-4o"}, {"provider": "anthropic", "name": "claude-x"},
	}})
	if err != nil || len(cascade.Providers) != 2 || cascade.Providers[1]["provider"] != "anthropic" || cascade.Providers[1]["model"] != "claude-x" {
		t.Fatalf("cascade=%+v err=%v", cascade, err)
	}

	const parent = "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"
	parsed, err := c.TraceContextParse(ish.TraceContextParseRequest{Traceparent: parent})
	if err != nil || parsed.Traceparent.TraceId != "0123456789abcdef0123456789abcdef" || parsed.Traceparent.ParentId != "0123456789abcdef" || parsed.Traceparent.TraceFlags != "01" {
		t.Fatalf("parsed=%+v err=%v", parsed, err)
	}
	formatted, err := c.TraceContextFormat(ish.TraceContextFormatRequest{TraceId: "0123456789abcdef0123456789abcdef", ParentId: "0123456789abcdef"})
	if err != nil || formatted.Traceparent != parent {
		t.Fatalf("formatted=%+v err=%v", formatted, err)
	}
	child, err := c.TraceContextChild(ish.TraceContextChildRequest{Traceparent: parent, ChildSpanId: "abcdef0123456789"})
	if err != nil || child.Traceparent.TraceId != "0123456789abcdef0123456789abcdef" || child.Traceparent.ParentId != "abcdef0123456789" {
		t.Fatalf("child=%+v err=%v", child, err)
	}
	if _, err := c.TraceContextParse(ish.TraceContextParseRequest{Traceparent: "not-a-traceparent"}); err == nil {
		t.Fatal("Rust must reject a malformed traceparent")
	}

	schema := map[string]any{"type": "object", "properties": map[string]any{"token": map[string]any{"type": "string"}}}
	if ok, err := c.ToolAcceptsSecretPath(ish.ToolAcceptsSecretPathRequest{SecretInputPaths: []string{"token"}, Schema: schema, Path: ptr("token")}); err != nil || !ok.Accepted {
		t.Fatalf("declared path accepted=%+v err=%v", ok, err)
	}
	if ok, err := c.ToolAcceptsSecretPath(ish.ToolAcceptsSecretPathRequest{SecretInputPaths: []string{"token"}, Schema: schema, Path: ptr("other")}); err != nil || ok.Accepted {
		t.Fatalf("undeclared path accepted=%+v err=%v", ok, err)
	}
}

// TestCoverageOtelProjectionSpanAndExporter
func TestPortOtelProjectionSpanAndExporter(t *testing.T) {
	c := open(t)
	projected, err := c.OtelProject(ish.OtelProjectRequest{Value: "hello", Mode: ptr("full")})
	if err != nil || projected.Projected != "hello" {
		t.Fatalf("projected=%+v err=%v", projected, err)
	}
	span, err := c.OtelBuildSpan(ish.OtelBuildSpanRequest{
		TraceId: ptr("0123456789abcdef0123456789abcdef"), SpanId: ptr("0123456789abcdef"), NowNs: ptr(int64(1700000000000000000)),
		EntityType: ptr("tool"), EntityName: ptr("lookup"), DurationMs: ptr(5.0),
	})
	if err != nil || span.TraceId != "0123456789abcdef0123456789abcdef" || span.Name != "tool:lookup" || span.EndTimeUnixNano != "1700000000000000000" {
		t.Fatalf("span=%+v err=%v", span, err)
	}

	exporter, _, err := handleOf(c)(c.OtelExporterCreate(ish.OtelExporterCreateRequest{
		ExportToMemory: ptr(true), Disabled: ptr(false), Genai: ptr(false), ServiceName: ptr("svc"),
	}))
	if err != nil {
		t.Fatal(err)
	}
	defer exporter.Close()
	if spans, err := exporter.c.OtelExporterSpans(ish.OtelExporterSpansRequest{Handle: exporter.ID}); err != nil || spans.Spans == nil || len(spans.Spans) != 0 {
		t.Fatalf("spans before lifecycle=%+v err=%v", spans, err)
	}
	if _, err := exporter.c.OtelExporterOnLifecycle(ish.OtelExporterOnLifecycleRequest{Handle: exporter.ID, Request: map[string]any{"event": "after_tool", "context": map[string]any{
		"trace_id": "0123456789abcdef0123456789abcdef", "span_id": "0123456789abcdef",
		"entity_type": "tool", "entity_name": "lookup", "duration_ms": 5,
	}}}); err != nil {
		t.Fatal(err)
	}
	spans, err := exporter.c.OtelExporterSpans(ish.OtelExporterSpansRequest{Handle: exporter.ID})
	if err != nil || len(spans.Spans) != 1 {
		t.Fatalf("spans=%+v err=%v", spans, err)
	}
	first, _ := spans.Spans[0].(map[string]any)
	if first["name"] != "tool:lookup" || first["spanId"] != "0123456789abcdef" {
		t.Fatalf("spans=%+v", spans)
	}
}

// TestMutationPlanUpdateReturnsRustMarkdown
func TestPortPlanUpdateReturnsRustMarkdown(t *testing.T) {
	c := open(t)
	plan, _, err := handleOf(c)(c.PlanCreate(ish.PlanCreateRequest{}))
	if err != nil {
		t.Fatal(err)
	}
	defer plan.Close()
	md, err := plan.c.PlanUpdate(ish.PlanUpdateRequest{Handle: plan.ID, Steps: []ish.PlanUpdateRequestStepsItem{
		{Id: ptr("s1"), Title: ptr("Do thing"), Status: ptr("pending")}, {Id: ptr("s2"), Title: ptr("Other"), Status: ptr("done")},
	}})
	want := "- [ ] **#s1**: Do thing [PENDING]\n- [ ] **#s2**: Other [PENDING]"
	if err != nil || md.Markdown != want {
		t.Fatalf("markdown=%+v err=%v", md, err)
	}
}

// TestMutationDecisionsDecideReturnsRustAnswers
func TestPortDecisionsDecideReturnsRustAnswers(t *testing.T) {
	c := open(t)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.ReadAll(r.Body)
		w.Header().Set("content-type", "application/json")
		_, _ = w.Write([]byte(`{"answers":[{"name":"c","choice":"yes","confidence":0.9}],"usage":{"input_tokens":5,"output_tokens":3}}`))
	}))
	defer srv.Close()
	res, err := c.ModelDecide(ish.ModelDecideRequest{
		Provider: ptr("openai"), Model: ptr("m"), BaseUrl: ptr(srv.URL), ApiKey: ptr("k"), Input: "pick",
		Questions: []ish.ModelDecideRequestQuestionsItem{{Type: "choice", Name: "c", Instructions: "i", Choices: []string{"yes", "no"}}},
	})
	if err != nil {
		t.Fatal(err)
	}
	if res.Provider != "openai" || res.Model != "m" || res.InputTokens != 5 || res.OutputTokens != 3 || len(res.Answers) != 1 {
		t.Fatalf("decision=%+v", res)
	}
	first := res.Answers[0]
	if first.Name != "c" || first.Answer != "yes" || first.Confidence == nil || fmt.Sprint(*first.Confidence) != "0.9" {
		t.Fatalf("decision=%+v", res)
	}
}

// TestMutationPromptAssembleReturnsRustPrompt
func TestPortPromptAssembleReturnsRustPrompt(t *testing.T) {
	c := open(t)
	got, err := c.PromptAssemble(ish.PromptAssembleRequest{
		BaseInstructions:   ptr("BASE"),
		Subagents:          []ish.PromptAssembleRequestSubagentsItem{{Name: "helper", Description: "helps"}},
		ContextProjections: []ish.PromptAssembleRequestContextProjectionsItem{{Key: "k1", Value: "v1"}},
		ContextBlock:       ptr("CTX"),
	})
	want := "BASE\n\n### Available Subagents\nDelegate to subagents using the `task` tool:\n- `helper`: helps\n\n### Shared Context: `k1`\nv1\n\nCTX"
	if err != nil || got.Prompt != want {
		t.Fatalf("prompt=%+v err=%v", got, err)
	}
}

// TestMutationAguiEventValidateReturnsRustEvent
func TestPortAguiEventValidateReturnsRustEvent(t *testing.T) {
	c := open(t)
	res, err := c.AguiEventValidate(ish.AguiEventValidateRequest{EventType: "token", Data: map[string]any{"text": "hi"}, Timestamp: ptr(1.5)})
	if err != nil {
		t.Fatal(err)
	}
	if !res.Valid || res.Timestamp == nil || fmt.Sprint(*res.Timestamp) != "1.5" {
		t.Fatalf("validated=%+v", res)
	}
}

// EventsHandle.Poll and Unsubscribe are scoped to the bus: Rust refuses another bus's subscription.
func TestEventsHandlePollAndUnsubscribeAreScopedToTheBus(t *testing.T) {
	c := open(t)
	bus := ptEventBus(t, c, ish.EventsCreateRequest{})
	other := ptEventBus(t, c, ish.EventsCreateRequest{})
	sub, err := bus.c.EventsSubscribe(ish.EventsSubscribeRequest{Handle: bus.ID})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := bus.c.EventsPublish(ish.EventsPublishRequest{Handle: bus.ID, Topic: ptr("t"), Payload: 1}); err != nil {
		t.Fatal(err)
	}
	if _, err := other.c.EventsPoll(ish.EventsPollRequest{Handle: &other.ID, Subscription: sub.Subscription}); err == nil || !strings.Contains(err.Error(), "does not belong") {
		t.Fatalf("another bus polled the subscription: %v", err)
	}
	polled, err := bus.c.EventsPoll(ish.EventsPollRequest{Handle: &bus.ID, Subscription: sub.Subscription})
	if err != nil || len(polled.Messages) != 1 {
		t.Fatalf("poll: %+v err=%v", polled, err)
	}
	if _, err := other.c.EventsUnsubscribe(ish.EventsUnsubscribeRequest{Handle: &other.ID, Subscription: sub.Subscription}); err == nil {
		t.Fatal("another bus unsubscribed the subscription")
	}
	gone, err := bus.c.EventsUnsubscribe(ish.EventsUnsubscribeRequest{Handle: &bus.ID, Subscription: sub.Subscription})
	if err != nil || !gone.Unsubscribed {
		t.Fatalf("unsubscribe: %+v err=%v", gone, err)
	}
}
