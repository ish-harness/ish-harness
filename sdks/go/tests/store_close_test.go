package tests

import (
	"errors"
	"os"
	"os/exec"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

// A failed close of a connector store is told once: Close returns it and nothing is warned; a store nobody closed is one warning.
func TestAFailedStoreCloseIsToldOnce(t *testing.T) {
	const child = "ISH_TEST_STORE_CLOSE_CHILD"
	if part := os.Getenv(child); part != "" {
		closed := make(chan struct{}, 1)
		open := func() *ish.Persistence {
			store, err := ish.NewPersistence(ish.PersistenceOptions{
				Storage:      func(types.StorageRequest) (any, error) { return nil, nil },
				StorageClose: func() error { closed <- struct{}{}; return errors.New("disk close failed") },
			})
			if err != nil {
				t.Fatal(err)
			}
			return store
		}
		if part == "close" {
			if err := open().Close(); err == nil || !strings.Contains(err.Error(), "disk close failed") {
				t.Fatalf("close answered %v", err)
			}
			return
		}
		open()
		for range 500 {
			runtime.GC()
			select {
			case <-closed:
				time.Sleep(time.Second) // the warning follows the close function
				return
			case <-time.After(20 * time.Millisecond):
			}
		}
		t.Fatal("the store was never released")
	}
	for part, warnings := range map[string]int{"close": 0, "drop": 1} {
		command := exec.Command(os.Args[0], "-test.run=^TestAFailedStoreCloseIsToldOnce$", "-test.timeout=1m")
		command.Env = append(os.Environ(), child+"="+part)
		output, err := command.CombinedOutput()
		text := string(output)
		if err != nil || strings.Count(text, "ish: warning:") != warnings || warnings == 1 && !strings.Contains(text, "disk close failed") {
			t.Fatalf("%s: want %d warnings, got %v\n%s", part, warnings, err, text)
		}
	}
}
