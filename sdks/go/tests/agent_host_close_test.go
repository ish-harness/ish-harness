// A process that closes a session and exits at once ends cleanly: the closed notice of the agent's functions may still be on its way.
package tests

import (
	"bytes"
	"os"
	"os/exec"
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
	if err != nil {
		t.Fatal(err)
	}
	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
	os.Exit(0)
}

// agentHostChildRun runs the child and fails the test unless it exits with 0 and writes nothing to standard error.
func agentHostChildRun(t *testing.T, part string) {
	command := exec.Command(os.Args[0], "-test.run=^TestAgentHostChild$")
	command.Env = append(os.Environ(), agentHostChild+"="+part)
	var output, errors bytes.Buffer
	command.Stdout, command.Stderr = &output, &errors
	if err := command.Run(); err != nil || errors.Len() > 0 {
		t.Errorf("the child: %v\n%s%s", err, &output, &errors)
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
