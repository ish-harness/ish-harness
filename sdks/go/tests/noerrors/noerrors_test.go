// A program that imports only package ish, never ish/errors: a failure is still returned, as an error.
package noerrors

import (
	"os"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func TestMain(m *testing.M) {
	home, err := os.MkdirTemp("", "ish-test-home-")
	if err != nil {
		panic(err)
	}
	for _, name := range []string{"HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR"} {
		if err := os.Setenv(name, home); err != nil {
			panic(err)
		}
	}
	code := m.Run()
	_ = os.RemoveAll(home)
	os.Exit(code)
}

func TestAFailingCallReturnsItsError(t *testing.T) {
	agent := ish.Agent{Model: "no-such-provider/model"}
	if _, err := agent.LoadSession("a session that was never stored"); err == nil || err.Error() == "" {
		t.Fatalf("loading an unknown session answered %v", err)
	}
	if _, err := agent.Run("hello"); err == nil || err.Error() == "" {
		t.Fatalf("a run without a provider answered %v", err)
	}
}
