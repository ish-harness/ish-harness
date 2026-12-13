package tests

import (
	"context"
	"errors"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// hostSub is a host subagent served by fn.
func hostSub(t *testing.T, name, description string, fn func(ctx context.Context, task string) (any, error)) *ish.HostSubagent {
	t.Helper()
	s, err := ish.NewHostSubagent(name, description, ish.HostSubagentFunc(func(ctx context.Context, task string, _ *string) (any, error) { return fn(ctx, task) }), nil)
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func open(t *testing.T) *ish.Client {
	t.Helper()
	c, err := ish.NewClient("")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func TestTypedHandleRoundTrip(t *testing.T) {
	c := open(t)
	h, resp, err := handleOf(c)(c.ContextCreate(ish.ContextCreateRequest{}))
	if err != nil || h.ID == "" || resp.(*ish.ContextCreateResponse).Handle != h.ID {
		t.Fatalf("create: %v %v %v", h, resp, err)
	}
	if err := h.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestErrorEnvelopeBecomesError(t *testing.T) {
	c := open(t)
	_, err := c.Invoke("no.such.operation", nil)
	var e *ish.Error
	if !errors.As(err, &e) || e.Error() == "" {
		t.Fatalf("want *ish.Error, got %#v", err)
	}
}

func TestEveryOperationIsTyped(t *testing.T) {
	c := open(t)
	typed, err := c.AbiSchema(ish.AbiSchemaRequest{})
	if err != nil || typed.AbiVersion == "" || len(typed.Operations) == 0 {
		t.Fatalf("abi.schema: %v %v", typed, err)
	}
	created, err := c.AcpCreate(ish.AcpCreateRequest{})
	if err != nil || created.Handle == "" {
		t.Fatalf("acp.create: %v %v", created, err)
	}
}
