package main

import (
	"errors"
	"path/filepath"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/internal/core"
)

// A request that cannot hold the payload says so before anything is sent; a lost member and an unreadable answer fail the run.
func TestOnlyAnUnholdableRequestGoesAsWritten(t *testing.T) {
	t.Setenv("ISH_CONFORMANCE_FILLED_MEMBERS", filepath.Join("..", "..", "..", "conformance", "filled_members.json"))
	send := func(payload string) (lost any, err error) {
		defer func() { lost = recover() }()
		_, err = typedSend[any]("abi.validate", []byte(payload), map[string]any{}, true)
		return nil, err
	}
	if lost, err := send(`{"operation":"abi.schema"}`); lost == nil {
		t.Errorf("a lost declared member gave %v", err)
	}
	if lost, err := send(`{"no_such_member":1}`); lost != nil || !errors.As(err, new(unholdable)) || errorCode(err) != "decode_failed" {
		t.Errorf("an undeclared name: %v, %v", lost, err)
	}
	failed := func() (failed any) {
		defer func() { failed = recover() }()
		answered[int]("abi.schema", core.Raw(`{}`))
		return nil
	}()
	if failed == nil {
		t.Error("an answer the response type cannot read did not fail the run")
	}
}

// The run is not a typed call, and its request is built before anything is sent: one it cannot hold is asked of Rust as written.
func TestARunRequestThatCannotBeBuiltIsUnholdable(t *testing.T) {
	for name, members := range map[string]map[string]any{
		"a fractional cap": {"user_prompt": "hi", "max_total_tokens": 100000.5},
		"a text for tools": {"user_prompt": "hi", "tools": []any{map[string]any{"name": "t", "description": 1.5}}},
	} {
		if _, err := (AgentRunRequest{AdditionalProperties: members}).toSDK(); !errors.As(err, new(unholdable)) {
			t.Errorf("%s: %v", name, err)
		}
	}
}
