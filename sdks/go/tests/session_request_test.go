// What a session, a server and a validation send: one `agent.request.layer` over the agent's own members and nothing else, as every SDK does.
package tests

import (
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

const sessionRequestChild = "ISH_TEST_SESSION_REQUEST_CHILD"

// The requests are read from the core's trace, which a process opens once, so they are sent by a child process.
func TestASessionIsStartedAndLoadedWithTheRequestsEverySDKSends(t *testing.T) {
	if os.Getenv(sessionRequestChild) != "" {
		sendSessionRequests(t)
		return
	}
	trace := filepath.Join(t.TempDir(), "trace")
	child := exec.Command(os.Args[0], "-test.run=^TestASessionIsStartedAndLoadedWithTheRequestsEverySDKSends$", "-test.v")
	child.Env = append(os.Environ(), sessionRequestChild+"=1", "ISH_ABI_TRACE_FILE="+trace)
	if output, err := child.CombinedOutput(); err != nil {
		t.Fatalf("the child: %v\n%s", err, output)
	}
	written, err := os.ReadFile(trace)
	if err != nil {
		t.Fatal(err)
	}
	sent := map[string][]string{}
	for line := range strings.Lines(string(written)) {
		operation, request, _ := strings.Cut(strings.TrimSpace(line), "\t")
		sent[operation] = append(sent[operation], request)
	}
	one := `{"layers":[{"session_id":"traced"}]}`
	for operation, want := range map[string][]string{
		"agent.request.layer":    {one, one, one, one},
		"agent.options.validate": {`{"options":{"session_id":"traced"}}`},
		"session.start":          {`{"agent":{"session_id":"traced"}}`, `{"agent":{"session_id":"traced"},"options":{"mode":"ask"}}`},
		"session.load":           {`{"agent":{"session_id":"traced"},"mcp_servers":[],"session_id":"stored"}`},
	} {
		if !slices.Equal(sent[operation], want) {
			t.Errorf("%s was sent %q, want %q", operation, sent[operation], want)
		}
	}
}

func sendSessionRequests(t *testing.T) {
	t.Helper()
	agent := ish.Agent{SessionID: new("traced")}
	if err := agent.Validate(); err != nil {
		t.Fatal(err)
	}
	start := func(session *ish.AgentSession, err error) {
		if err != nil {
			t.Fatal(err)
		}
		if err := session.Close(); err != nil {
			t.Fatal(err)
		}
	}
	start(agent.StartSession())
	start(agent.StartSessionWith(types.AgentSessionOptions{Mode: new(types.SessionMode("ask"))}))
	if _, err := agent.LoadSessionWith("stored", types.SessionLoadRequest{McpServers: &[]types.McpServerSpec{}}); err == nil {
		t.Fatal("a session that was never stored was loaded")
	}
}
