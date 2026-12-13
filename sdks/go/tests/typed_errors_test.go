package tests

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// Typed errors (generated from crates/ish-core/schemas/error-codes.json) and host-callback cause identity: the *Error
// Rust returns carries exactly the error of the callback its envelope names (details.callback_id).

// typedErrors lists every catalogue type with its sentinel and typed view. TestEveryCatalogueCodeHasItsTypedError fails
// when the catalogue gains a type this table (and so the generator output) lacks.
var typedErrors = map[string]struct {
	sentinel error
	view     any
}{
	"ApprovalRequired":              {ish.ErrApprovalRequired, (*ish.ApprovalRequiredError)(nil)},
	"BudgetExceeded":                {ish.ErrBudgetExceeded, (*ish.BudgetExceededError)(nil)},
	"GuardrailViolation":            {ish.ErrGuardrailViolation, (*ish.GuardrailViolationError)(nil)},
	"GuardrailConfiguration":        {ish.ErrGuardrailConfiguration, (*ish.GuardrailConfigurationError)(nil)},
	"CostConfiguration":             {ish.ErrCostConfiguration, (*ish.CostConfigurationError)(nil)},
	"StructuredOutputConfiguration": {ish.ErrStructuredOutputConfiguration, (*ish.StructuredOutputConfigurationError)(nil)},
	"SessionPersistence":            {ish.ErrSessionPersistence, (*ish.SessionPersistenceError)(nil)},
	"Trace":                         {ish.ErrTrace, (*ish.TraceError)(nil)},
	"ToolExecution":                 {ish.ErrToolExecution, (*ish.ToolExecutionError)(nil)},
	"ToolDispatch":                  {ish.ErrToolDispatch, (*ish.ToolDispatchError)(nil)},
	"ModelUsage":                    {ish.ErrModelUsage, (*ish.ModelUsageError)(nil)},
	"ModelFailure":                  {ish.ErrModelFailure, (*ish.ModelFailureError)(nil)},
	"Checkpoint":                    {ish.ErrCheckpoint, (*ish.CheckpointError)(nil)},
	"RecursionDepthExceeded":        {ish.ErrRecursionDepthExceeded, (*ish.RecursionDepthExceededError)(nil)},
	"CircularDelegation":            {ish.ErrCircularDelegation, (*ish.CircularDelegationError)(nil)},
	"InvalidDelegation":             {ish.ErrInvalidDelegation, (*ish.InvalidDelegationError)(nil)},
	"DataPlanePolicyViolation":      {ish.ErrDataPlanePolicyViolation, (*ish.DataPlanePolicyViolationError)(nil)},
	"MissingHandle":                 {ish.ErrMissingHandle, (*ish.MissingHandleError)(nil)},
	"Ambiguity":                     {ish.ErrAmbiguity, (*ish.AmbiguityError)(nil)},
	"DataPlanePolicy":               {ish.ErrDataPlanePolicy, (*ish.DataPlanePolicyError)(nil)},
	"SecurityPolicy":                {ish.ErrSecurityPolicy, (*ish.SecurityPolicyError)(nil)},
	"Cancelled":                     {ish.ErrCancelled, (*ish.CancelledError)(nil)},
	"HandlerTimeout":                {ish.ErrHandlerTimeout, (*ish.HandlerTimeoutError)(nil)},
	"AsyncHandlerInSyncCall":        {ish.ErrAsyncHandlerInSyncCall, (*ish.AsyncHandlerInSyncCallError)(nil)},
	"BlockingCallInAsyncContext":    {ish.ErrBlockingCallInAsyncContext, (*ish.BlockingCallInAsyncContextError)(nil)},
	"StreamHandlerFailed":           {ish.ErrStreamHandlerFailed, (*ish.StreamHandlerFailedError)(nil)},
	"HostCallbackFailed":            {ish.ErrHostCallbackFailed, (*ish.HostCallbackFailedError)(nil)},
	"HostCallbackNotRegistered":     {ish.ErrHostCallbackNotRegistered, (*ish.HostCallbackNotRegisteredError)(nil)},
	"StatusLookupNotProvided":       {ish.ErrStatusLookupNotProvided, (*ish.StatusLookupNotProvidedError)(nil)},
	"McpCatalog":                    {ish.ErrMcpCatalog, (*ish.McpCatalogError)(nil)},
	"LifecycleHookFailed":           {ish.ErrLifecycleHookFailed, (*ish.LifecycleHookFailedError)(nil)},
	"ManualReconciliationRequired":  {ish.ErrManualReconciliationRequired, (*ish.ManualReconciliationRequiredError)(nil)},
	"InvalidArgument":               {ish.ErrInvalidArgument, (*ish.InvalidArgumentError)(nil)},
	"InvalidType":                   {ish.ErrInvalidType, (*ish.InvalidTypeError)(nil)},
	"RevisionConflict":              {ish.ErrRevisionConflict, (*ish.RevisionConflictError)(nil)},
	"BlobNotFound":                  {ish.ErrBlobNotFound, (*ish.BlobNotFoundError)(nil)},
	"ContextKeyNotFound":            {ish.ErrContextKeyNotFound, (*ish.ContextKeyNotFoundError)(nil)},
	"FileNotFound":                  {ish.ErrFileNotFound, (*ish.FileNotFoundError)(nil)},
	"PermissionDenied":              {ish.ErrPermissionDenied, (*ish.PermissionDeniedError)(nil)},
	"FeatureDisabled":               {ish.ErrFeatureDisabled, (*ish.FeatureDisabledError)(nil)},
	"Unimplemented":                 {ish.ErrUnimplemented, (*ish.UnimplementedError)(nil)},
}

type catalogue struct {
	CallbackDetails map[string]json.RawMessage `json:"callback_details"`
	Codes           map[string]struct {
		Type    string `json:"type"`
		Details map[string]struct {
			Type any `json:"type"`
		} `json:"details"`
	} `json:"codes"`
}

func loadCatalogue(t *testing.T) catalogue {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "crates", "ish-core", "schemas", "error-codes.json"))
	if err != nil {
		t.Fatal(err)
	}
	var cat catalogue
	if err := json.Unmarshal(raw, &cat); err != nil {
		t.Fatal(err)
	}
	return cat
}

// sampleDetail is a value of the member's JSON type.
func sampleDetail(kind any) any {
	switch kind {
	case "integer", "number":
		return 7
	case "object":
		return map[string]any{"k": "v"}
	case "array":
		return []any{"x"}
	case "boolean":
		return true
	}
	return "sample"
}

// Every catalogue code maps to the sentinel and typed view of its type; the view carries each detail member and the
// callback members, and other types' sentinels and views do not match.
func TestEveryCatalogueCodeHasItsTypedError(t *testing.T) {
	cat := loadCatalogue(t)
	for code, entry := range cat.Codes {
		want, ok := typedErrors[entry.Type]
		if !ok {
			t.Fatalf("catalogue type %s (code %s) has no typed error in this test", entry.Type, code)
		}
		details := map[string]any{"callback_id": 42, "callback_kind": "tool", "callback_name": "lookup"}
		for name, member := range entry.Details {
			details[name] = sampleDetail(member.Type)
		}
		cause := errors.New("host cause")
		var err error = ish.NewError("failed: "+code, code, details, cause)
		if !errors.Is(err, want.sentinel) || !errors.Is(err, cause) {
			t.Fatalf("%s: errors.Is must match %v and the cause", code, want.sentinel)
		}
		target := reflect.New(reflect.TypeOf(want.view))
		if !errors.As(err, target.Interface()) {
			t.Fatalf("%s: errors.As must fill %T", code, want.view)
		}
		view := target.Elem().Elem()
		if errors.Unwrap(target.Elem().Interface().(error)) != err {
			t.Fatalf("%s: the view unwraps to the *Error", code)
		}
		if ishErr := err.(*ish.Error); ishErr.CallbackID() != 42 || ishErr.CallbackKind() != "tool" || ishErr.CallbackName() != "lookup" {
			t.Fatalf("%s: callback members not read from the *Error", code)
		}
		if view.FieldByName("CallbackID").Uint() != 42 || view.FieldByName("CallbackKind").String() != "tool" || view.FieldByName("CallbackName").String() != "lookup" {
			t.Fatalf("%s: callback members not read: %+v", code, view.Interface())
		}
		for i := 0; i < view.NumField(); i++ {
			tag := view.Type().Field(i).Tag.Get("json")
			if _, listed := entry.Details[tag]; listed && view.Field(i).IsZero() {
				t.Fatalf("%s: detail %s not read into %s", code, tag, view.Type().Field(i).Name)
			}
		}
		typed := target.Elem().Interface().(error)
		if !errors.Is(typed, want.sentinel) || !errors.Is(typed, cause) {
			t.Fatalf("%s: the typed view matches its sentinel and reaches the cause", code)
		}
		for other, o := range typedErrors {
			if other == entry.Type {
				continue
			}
			if errors.Is(err, o.sentinel) || errors.As(err, reflect.New(reflect.TypeOf(o.view)).Interface()) {
				t.Fatalf("%s must not match the %s typed error", code, other)
			}
		}
	}
	unknown := &ish.Error{Code: "no_such_code"}
	var budget *ish.BudgetExceededError
	if errors.As(unknown, &budget) || errors.Is(unknown, ish.ErrBudgetExceeded) {
		t.Fatal("an unknown code is only the base *Error")
	}
}

// approvalRun runs an agent whose only tool requires approval; the host model asks for it once.
func approvalRun(t *testing.T, c *ish.Client) error {
	t.Helper()
	prompt, yes := "write it", true
	tool := objectTool("write_file")
	tool.RequiresApproval = &yes
	tool.Execute = ish.ToolFunc(func(context.Context, map[string]any) (any, error) {
		t.Error("a tool that requires approval must not run before approval")
		return nil, nil
	})
	_, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt: &prompt, InitialSourceData: map[string]string{"doc": "contents"},
		Tools: []ish.Tool{tool},
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			return modelReply("", toolCall("c1", "write_file", map[string]any{"path": "a.txt"})), nil
		}),
	})
	return err
}

func TestAgentApprovalRequiredErrorCarriesAllSixFields(t *testing.T) {
	c := open(t)
	err := approvalRun(t, c)
	var approval *ish.ApprovalRequiredError
	if !errors.Is(err, ish.ErrApprovalRequired) || !errors.As(err, &approval) {
		t.Fatalf("want an approval_required *Error, got %#v", err)
	}
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || ishErr.Code != "approval_required" || approval.Unwrap() != error(ishErr) {
		t.Fatalf("the concrete error stays *ish.Error: %#v", err)
	}
	if approval.Reason == "" || approval.SnapshotID == "" || approval.Error() != "Approval required: "+approval.Reason {
		t.Fatalf("reason / snapshot id: %+v", approval)
	}
	if approval.Action["name"] != "write_file" {
		t.Fatalf("action: %+v", approval.Action)
	}
	if len(approval.History) == 0 {
		t.Fatalf("history: %+v", approval.History)
	}
	if approval.SourceData == nil || approval.InheritedSourceData == nil {
		t.Fatalf("source data registers: %+v / %+v", approval.SourceData, approval.InheritedSourceData)
	}
	if approval.CallbackID != 0 {
		t.Fatalf("an approval names no failed callback: %d", approval.CallbackID)
	}
}

func TestAgentBudgetExceededIsTyped(t *testing.T) {
	c := open(t)
	prompt, limit := "spend", int64(1)
	_, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt: &prompt, MaxTotalTokens: &limit, OnBudgetExceeded: ptr(ish.AgentRunRequestOnBudgetExceededRaise),
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			return map[string]any{"content": "done", "tool_calls": []any{}, "prompt_tokens": 50, "completion_tokens": 50}, nil
		}),
	})
	var budget *ish.BudgetExceededError
	if !errors.Is(err, ish.ErrBudgetExceeded) || !errors.As(err, &budget) {
		t.Fatalf("want budget_exceeded, got %#v", err)
	}
	if budget.TotalTokens < 100 || budget.Reason == "" || errors.Unwrap(budget.Unwrap()) != nil {
		t.Fatalf("budget details: %+v", budget)
	}
}

// A fatal host callback (here the model) that fails the run: the *ish.Error carries exactly its error.
func TestFailedModelCallbackIsTheCause(t *testing.T) {
	c := open(t)
	prompt := "go"
	_, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt:    &prompt,
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return nil, &hostTypedError{code: 3} }),
	})
	var ishErr *ish.Error
	var typed *hostTypedError
	if !errors.As(err, &ishErr) || !errors.As(err, &typed) || typed.code != 3 || ishErr.Unwrap() != error(typed) {
		t.Fatalf("want an *ish.Error whose Cause is the model's error, got %#v", err)
	}
	var view *ish.ModelFailureError
	if errors.As(err, &view) && view.CallbackKind != "model" {
		t.Fatalf("callback kind: %+v", view)
	}
}

// A tool error the model saw (recovered) is not the cause of a later, unrelated failure.
func TestRecoveredToolErrorIsNotAttached(t *testing.T) {
	c := open(t)
	prompt := "go"
	recovered := errors.New("recovered tool failure")
	turn := 0
	_, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt: &prompt,
		Tools:      []ish.Tool{{Name: "flaky", Parameters: objectSchema(), Execute: ish.ToolFunc(func(context.Context, map[string]any) (any, error) { return nil, recovered })}},
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) {
			turn++
			if turn == 1 {
				return modelReply("", toolCall("1", "flaky", map[string]any{})), nil
			}
			return nil, errHostSentinel
		}),
	})
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || ishErr.Unwrap() != errHostSentinel || errors.Is(err, recovered) {
		t.Fatalf("want exactly the model's error as Cause, got %#v", err)
	}
}

// A side effect: the *ish.Error carries exactly the execute error that failed it, never an earlier, different failure
// (an earlier failed side effect on the same store).
func TestSideEffectCauseIsExactlyTheFailingCallback(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	effects, err := ish.NewTransactionalSideEffect(store)
	if err != nil {
		t.Fatal(err)
	}
	earlier := errors.New("earlier side effect failure")
	run := func(id string, failure error) error {
		req := ish.TransactionalSideEffectRunRequest{IntentId: id, StepId: "step", IdempotencyKey: id + "-key", ToolName: "charge",
			Arguments: map[string]any{"amount": 7}, CapabilityTier: ish.TransactionalSideEffectRunRequestCapabilityTierStableIdempotency}
		_, err := effects.Execute(context.Background(), req, ish.ExecutorFunc(func(context.Context, any) (any, error) {
			return nil, failure
		}), nil)
		return err
	}
	if err := run("first", earlier); !errors.Is(err, earlier) {
		t.Fatalf("first side effect: %#v", err)
	}
	err = run("second", errHostSentinel)
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || ishErr.Unwrap() != errHostSentinel || errors.Is(err, earlier) {
		t.Fatalf("want an *ish.Error whose Cause is exactly the second execute error, got %#v", err)
	}
	var view *ish.HostCallbackFailedError
	if errors.As(err, &view) && view.CallbackID == 0 {
		t.Fatalf("a host_callback_failed error names its callback: %+v", view)
	}
}

// Workflow step and A2A endpoint: exact identity (not only errors.Is) of the host error.
func TestStepAndEndpointCauseIsExactlyTheHostError(t *testing.T) {
	c := open(t)
	store, err := ish.NewPersistenceStore(c, ish.PersistenceCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	g := ish.NewWorkflowGraphBuilder().Entry("a").AddStep("a", "fails").AddEdge("a", "END").Build()
	_, err = c.WorkflowGraphRunHandlers(context.Background(), ish.WorkflowGraphRunRequest{Graph: g, Handle: store.Handle, WorkflowId: "graph-exact", InitialState: map[string]any{}},
		map[string]ish.StepHandler{"fails": ish.StepFunc(func(context.Context, string, any) (any, error) { return nil, errHostSentinel })}, nil)
	var ishErr *ish.Error
	if !errors.As(err, &ishErr) || ishErr.Unwrap() != errHostSentinel {
		t.Fatalf("graph step: want Cause == host error, got %#v", err)
	}
	router, err := ish.NewA2ARouter(c, ish.A2aCreateRequest{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = router.Close() })
	endpointErr := &hostTypedError{code: 9}
	if err := router.RegisterEndpoint("bad", ish.HostFunc(func(context.Context, map[string]any) (any, error) { return nil, endpointErr })); err != nil {
		t.Fatal(err)
	}
	message, err := router.CreateMessage(ish.A2aMessageCreateRequest{Sender: ptr("c"), Recipient: ptr("bad"), Action: ptr("a")})
	if err != nil {
		t.Fatal(err)
	}
	_, err = router.Send(context.Background(), message)
	var typed *hostTypedError
	if !errors.As(err, &ishErr) || ishErr.Unwrap() != error(endpointErr) || !errors.As(err, &typed) || typed != endpointErr {
		t.Fatalf("A2A endpoint: want Cause == host error, got %#v", err)
	}
}

func TestDefaultTraceIDIsRustTrID(t *testing.T) {
	c := open(t)
	prompt := "hi"
	res, err := c.Run(context.Background(), ish.AgentRequest{
		UserPrompt:    &prompt,
		ModelProvider: mapModel(func(context.Context, map[string]any) (map[string]any, error) { return modelReply("ok"), nil }),
	})
	if err != nil {
		t.Fatal(err)
	}
	if !regexp.MustCompile(`^tr_[0-9a-f]{32}$`).MatchString(res.TraceId) {
		t.Fatalf("default trace id %q", res.TraceId)
	}
	if strings.Contains(res.TraceId, "-") {
		t.Fatal("not a uuid")
	}
}
