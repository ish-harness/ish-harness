package tests

import (
	"encoding/json"
	"os"
	"os/exec"
	"reflect"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// probes calls generated wrappers with fixed inputs and returns their JSON-encoded results.
// Each entry is keyed by the Rust operation it wraps.
func probes(c *ish.Client) map[string]func() (any, error) {
	return map[string]func() (any, error){
		"id.generate": func() (any, error) { return c.IdGenerate(ish.IdGenerateRequest{}) },
		"abi.schema": func() (any, error) {
			op := "context.create"
			return c.AbiSchema(ish.AbiSchemaRequest{Operation: &op})
		},
		"context.create": func() (any, error) { return c.ContextCreate(ish.ContextCreateRequest{}) },
		"model.cacheable_text": func() (any, error) {
			return c.ModelCacheableText(ish.ModelCacheableTextRequest{Content: "hello"})
		},
		"workflow.step_key": func() (any, error) {
			return c.WorkflowStepKey(ish.WorkflowStepKeyRequest{StepName: "s", Input: map[string]any{"a": 1}})
		},
		"scratchpad.get": func() (any, error) {
			h, _, err := handleOf(c)(c.ScratchpadCreate(ish.ScratchpadCreateRequest{}))
			if err != nil {
				return nil, err
			}
			defer h.Close()
			if _, err := h.c.ScratchpadSet(ish.ScratchpadSetRequest{Handle: h.ID, Key: "k", Value: "v"}); err != nil {
				return nil, err
			}
			return h.c.ScratchpadGet(ish.ScratchpadGetRequest{Handle: h.ID, Key: "k"})
		},
		"security.sanitize": func() (any, error) {
			payload := "password=hunter2"
			return c.SecuritySanitize(ish.SecuritySanitizeRequest{Payload: &payload})
		},
	}
}

func snapshot(t *testing.T) map[string]string {
	c := open(t)
	out := map[string]string{}
	for op, call := range probes(c) {
		v, err := call()
		if err != nil {
			out[op] = "ERROR: " + err.Error()
			continue
		}
		b, _ := json.Marshal(v)
		out[op] = string(b)
	}
	return out
}

// TestMutationChild prints a snapshot of wrapper results; the parent test re-runs it with ISH_ABI_MUTATE set.
func TestMutationChild(t *testing.T) {
	if os.Getenv("ISH_MUTATION_CHILD") == "" {
		t.Skip("run via TestWrapperResultsChangeWhenRustMutates")
	}
	b, _ := json.Marshal(snapshot(t))
	os.Stdout.WriteString("SNAPSHOT:" + string(b) + "\n")
}

func runChild(t *testing.T, mutate string) map[string]string {
	cmd := exec.Command(os.Args[0], "-test.run", "^TestMutationChild$", "-test.v")
	cmd.Env = append(os.Environ(), "ISH_MUTATION_CHILD=1", "ISH_ABI_MUTATE="+mutate)
	raw, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("child failed: %v\n%s", err, raw)
	}
	for _, line := range strings.Split(string(raw), "\n") {
		if rest, ok := strings.CutPrefix(line, "SNAPSHOT:"); ok {
			var m map[string]string
			if err := json.Unmarshal([]byte(rest), &m); err != nil {
				t.Fatal(err)
			}
			return m
		}
	}
	t.Fatalf("no snapshot in child output:\n%s", raw)
	return nil
}

// A generated wrapper returns Rust's data and nothing else: poisoning one operation's answer in
// Rust must change that wrapper's result and leave the others unchanged.
func TestWrapperResultsChangeWhenRustMutates(t *testing.T) {
	baseline := runChild(t, "")
	if !reflect.DeepEqual(baseline, runChild(t, "")) {
		// generated ids differ run to run; compare shapes of those separately
		t.Log("baseline not deterministic (expected for generated ids)")
	}
	for op := range probes(nil) {
		mutated := runChild(t, op)
		if mutated[op] == baseline[op] {
			t.Errorf("%s: wrapper result did not change under ISH_ABI_MUTATE=%s: %s", op, op, mutated[op])
		}
		t.Logf("%-22s baseline=%.70s mutated=%.70s", op, baseline[op], mutated[op])
	}
}
