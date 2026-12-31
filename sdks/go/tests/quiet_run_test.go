package tests

import (
	"os"
	"os/exec"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// An ordinary run, stream and session, read to their end, closed unread and left early, warn of nothing. A child process, so that
// all of standard error is read, the library's own lines too.
func TestOrdinaryRunsStreamsAndSessionsPrintNoWarning(t *testing.T) {
	command := exec.Command(os.Args[0], "-test.run=^TestQuietRunChild$", "-test.v")
	command.Env = append(os.Environ(), "ISH_TEST_QUIET_RUN_CHILD=1")
	var stderr strings.Builder
	command.Stderr = &stderr
	output, err := command.Output()
	if err != nil || !strings.Contains(string(output), "--- PASS: TestQuietRunChild") || strings.Contains(stderr.String(), "ish: warning") {
		t.Fatalf("the child: %v\n%s%s", err, output, stderr.String())
	}
}

// TestQuietRunChild is the child's part of TestOrdinaryRunsStreamsAndSessionsPrintNoWarning.
func TestQuietRunChild(t *testing.T) {
	if os.Getenv("ISH_TEST_QUIET_RUN_CHILD") == "" {
		t.Skip("run by TestOrdinaryRunsStreamsAndSessionsPrintNoWarning")
	}
	check := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	agent := ish.Agent{ModelHandler: streamingModel("a", "b")}
	_, err := agent.Run("x")
	check(err)
	readToEnd := func(stream *ish.AgentStream, err error) {
		t.Helper()
		check(err)
		for _, err := range stream.Events() {
			check(err)
		}
		_, err = stream.Result()
		check(err)
		check(stream.Close())
	}
	leftEarly := func(stream *ish.AgentStream, err error) {
		t.Helper()
		check(err)
		for _, err := range stream.Events() {
			check(err)
			break
		}
		check(stream.Close())
	}
	closedUnread := func(stream *ish.AgentStream, err error) {
		t.Helper()
		check(err)
		check(stream.Close())
	}
	readToEnd(agent.Stream("x"))
	leftEarly(agent.Stream("x"))
	closedUnread(agent.Stream("x"))
	for _, turn := range []func(*ish.AgentStream, error){readToEnd, leftEarly, closedUnread} {
		session, err := agent.StartSession()
		check(err)
		turn(session.Prompt("x"))
		check(session.Close())
	}
}
