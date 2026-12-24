package tests

import (
	"fmt"
	"os"
	"testing"
)

// The tests have a user's folder of their own: without a store given, a session goes to `<the user's data folder>/ish/sessions.db`, which is
// never the one of whoever runs the tests. The child processes of the tests use the folder of their parent.
func TestMain(m *testing.M) {
	if os.Getenv("ISH_TEST_HOME") != "" {
		os.Exit(m.Run())
	}
	home, err := os.MkdirTemp("", "ish-test-home-")
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	// the variables the core finds the data folder with (macOS, Windows, Linux), and the one a user may name another with
	for _, name := range []string{"ISH_TEST_HOME", "HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR"} {
		if err := os.Setenv(name, home); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	}
	code := m.Run()
	os.RemoveAll(home)
	os.Exit(code)
}
