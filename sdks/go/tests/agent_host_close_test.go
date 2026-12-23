// The handle of an agent's functions is closed when the call that opened it ends. When that close fails, the session the call made is closed too before the
// error is returned. And a process that closes a session and exits at once ends cleanly: the closed notice of the agent's functions may still be on its way.
package tests

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

const agentHostChild = "ISH_TEST_AGENT_HOST_CHILD"

func servingAgent() ish.Agent {
	echo := ish.Tool{Name: "echo", Description: "Echo", Parameters: "text: string", Function: func(arguments map[string]any, _ *ish.Cancellation) (any, error) { return arguments, nil }}
	return ish.Agent{Tools: []ish.Tool{echo}, ModelHandler: streamingModel()}
}

// TestAgentHostChild is the child's part of the tests below; the process ends inside it.
func TestAgentHostChild(t *testing.T) {
	part := os.Getenv(agentHostChild)
	if part == "" {
		t.Skip("run by the tests of this file")
	}
	session, err := servingAgent().StartSession()
	if part == "failing close" {
		if err == nil || session != nil || !strings.Contains(err.Error(), "fault injected into operation 'handle.close'") {
			t.Fatalf("a failing close answered %v, %v", session, err)
		}
		os.Exit(0)
	}
	if err != nil {
		t.Fatal(err)
	}
	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
	os.Exit(0)
}

// agentHostChildRun runs the child and fails the test unless it exits with 0 and writes nothing to standard error.
func agentHostChildRun(t *testing.T, part string, env ...string) {
	command := exec.Command(os.Args[0], "-test.run=^TestAgentHostChild$")
	command.Env = append(append(os.Environ(), agentHostChild+"="+part), env...)
	var output, errors bytes.Buffer
	command.Stdout, command.Stderr = &output, &errors
	if err := command.Run(); err != nil || errors.Len() > 0 {
		t.Errorf("the child: %v\n%s%s", err, &output, &errors)
	}
}

// Rust fails every handle.close in a child process (ISH_ABI_FAULT_INJECT is read once per process); its trace shows which handles were to be closed.
func TestASessionWhoseFunctionsHandleFailsToCloseIsClosedBeforeTheError(t *testing.T) {
	hooked := os.Getenv("ISH_TEST_HOOK_LIBRARY")
	if hooked == "" {
		t.Fatal("ISH_TEST_HOOK_LIBRARY is not set: build the test library with `cargo build -p ish-core --features abi-mutation-hook --target-dir target/test-hooks` and set ISH_TEST_HOOK_LIBRARY to the absolute path of the library it wrote.")
	}
	trace := filepath.Join(t.TempDir(), "abi.txt")
	agentHostChildRun(t, "failing close", "ISH_NATIVE_LIBRARY="+hooked, "ISH_ABI_FAULT_INJECT=handle.close", "ISH_ABI_TRACE_FILE="+trace)
	sent, err := os.ReadFile(trace)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(sent), "handle.close\t{\"handle\":\"agent_session_") {
		t.Fatalf("the session was not closed:\n%s", sent)
	}
}

func TestAProcessThatClosesASessionAndExitsAtOnceEndsCleanly(t *testing.T) {
	const children, together = 50, 4
	slots := make(chan struct{}, together)
	var running sync.WaitGroup
	for range children {
		slots <- struct{}{}
		running.Go(func() {
			defer func() { <-slots }()
			agentHostChildRun(t, "exit")
		})
	}
	running.Wait()
}
