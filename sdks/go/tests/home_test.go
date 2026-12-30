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
	// a key or endpoint of whoever runs the tests reaches no model provider
	for _, name := range []string{
		"OPENAI_API_KEY", "AZURE_AI_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY",
		"GOOGLE_API_KEY", "TYPESAFE_API_KEY", "JEV_API_KEY", "OPENAI_BASE_URL",
		"AZURE_AI_ENDPOINT", "ANTHROPIC_BASE_URL", "GEMINI_BASE_URL",
	} {
		os.Unsetenv(name)
	}
	// the variables the core finds the data folder with (macOS, Windows, Linux), and the one a user may name another with
	for _, name := range []string{"ISH_TEST_HOME", "HOME", "USERPROFILE", "APPDATA", "XDG_DATA_HOME", "ISH_CONFIG_DIR"} {
		if err := os.Setenv(name, home); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	}
	// a control plane started without a database keeps it, and its sessions, in the working folder
	if err := os.Chdir(home); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	code := m.Run()
	os.RemoveAll(home)
	os.Exit(code)
}
