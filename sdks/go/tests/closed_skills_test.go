package tests

import (
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// A closed Skills held by a tool is Rust's handle_closed where the tool is written, not the encoder's encode_failed.
func TestAClosedSkillCatalogOfAToolIsHandleClosed(t *testing.T) {
	catalog, err := ish.NewSkills()
	if err != nil {
		t.Fatal(err)
	}
	if err := catalog.Close(); err != nil {
		t.Fatal(err)
	}
	tool := ish.Tool{Name: "shut", Description: "d", Parameters: "city: string", RequiresSkill: new("deploy"), Skills: catalog,
		Function: func(map[string]any, *ish.Cancellation) (any, error) { return "x", nil }}
	_, err = (ish.Agent{Tools: []ish.Tool{tool}, ModelHandler: streamingModel("a")}).Run("x")
	if code := codeOf(t, err); code != "handle_closed" {
		t.Fatalf("the run: %v (%s)", err, code)
	}
}

// Where the agent and the run's options both hold a closed object, the agent's is reported.
func TestTheAgentsClosedHandleIsReportedBeforeTheRuns(t *testing.T) {
	context, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		t.Fatal(err)
	}
	catalog, err := ish.NewSkills()
	if err != nil {
		t.Fatal(err)
	}
	for _, close := range []func() error{context.Close, catalog.Close} {
		if err := close(); err != nil {
			t.Fatal(err)
		}
	}
	_, err = (ish.Agent{Context: context, ModelHandler: streamingModel("a")}).RunWith("x", types.AgentRunRequest{Skills: catalog})
	if code := codeOf(t, err); code != "handle_closed" || !strings.Contains(err.Error(), "Context is closed") {
		t.Fatalf("the run: %v (%s)", err, code)
	}
}
