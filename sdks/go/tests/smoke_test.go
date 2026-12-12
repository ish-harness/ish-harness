package tests

import (
	"errors"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func open(t *testing.T) *ish.Client {
	t.Helper()
	c, err := ish.Open("")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func TestTypedHandleRoundTrip(t *testing.T) {
	c := open(t)
	h, resp, err := c.ContextCreateHandle(ish.ContextCreateRequest{})
	if err != nil || h.ID == "" || resp.Handle != h.ID {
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
	if !errors.As(err, &e) || e.Message == "" {
		t.Fatalf("want *ish.Error, got %#v", err)
	}
}

func TestEveryOperationIsTyped(t *testing.T) {
	if len(ish.NeedsSchema) != 0 {
		t.Fatalf("operations without a Rust schema: %v", ish.NeedsSchema)
	}
	c := open(t)
	typed, err := c.AbiSchema(ish.AbiSchemaRequest{})
	if err != nil || typed.AbiVersion == "" || len(typed.Operations) == 0 {
		t.Fatalf("abi.schema: %v %v", typed, err)
	}
	if len(typed.Operations) != len(ish.AllOperations) {
		t.Fatalf("schema catalog covers %d of %d operations", len(typed.Operations), len(ish.AllOperations))
	}
	created, err := c.AcpCreate(ish.AcpCreateRequest{})
	if err != nil || created.Handle == "" {
		t.Fatalf("acp.create: %v %v", created, err)
	}
}
