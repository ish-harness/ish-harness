package tests

import (
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/native"
)

// nativeLibraryForTest is the library the other tests load (ISH_NATIVE_LIBRARY).
func nativeLibraryForTest(t *testing.T) string {
	t.Helper()
	path := strings.TrimSpace(os.Getenv(native.LibraryEnv))
	if path == "" {
		t.Skip("ISH_NATIVE_LIBRARY is not set")
	}
	abs, err := filepath.Abs(path)
	if err != nil {
		t.Fatal(err)
	}
	return abs
}

// The library is loaded once per process, so each lookup case runs in a fresh child process: the child runs the named
// test with ISH_TEST_LOAD set to arg and the given environment (ISH_NATIVE_LIBRARY and the loader path removed first;
// a variable given in env replaces the inherited one).
func inChild(t *testing.T, name, arg string, env ...string) (string, error) {
	t.Helper()
	cmd := exec.Command(os.Args[0], "-test.run=^"+name+"$", "-test.count=1")
	cmd.Dir = t.TempDir()
	cmd.Env = append(env, "ISH_TEST_LOAD="+arg)
	key := func(kv string) string {
		k := kv[:strings.IndexByte(kv, '=')]
		if runtime.GOOS == "windows" { // Windows variable names are case-insensitive (PATH and Path are one variable)
			k = strings.ToUpper(k)
		}
		return k
	}
	replaced := map[string]bool{}
	for _, kv := range cmd.Env {
		replaced[key(kv)] = true
	}
	for _, kv := range os.Environ() {
		if strings.IndexByte(kv, '=') <= 0 { // Windows' per-drive "=C:=C:\\..." entries
			cmd.Env = append(cmd.Env, kv)
			continue
		}
		switch k := key(kv); k {
		case strings.ToUpper(native.LibraryEnv), native.LibraryEnv, "DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH":
		default:
			if !replaced[k] {
				cmd.Env = append(cmd.Env, kv)
			}
		}
	}
	out, err := cmd.CombinedOutput()
	return string(out), err
}

// childOpen is the child side: it opens ISH_TEST_LOAD ("-": no explicit path) and prints the error, if any.
func childOpen(t *testing.T) bool {
	arg, ok := os.LookupEnv("ISH_TEST_LOAD")
	if !ok {
		return false
	}
	if arg == "-" {
		arg = ""
	}
	c, err := ish.NewClient(arg)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	c.Close()
	return true
}

func TestLibraryLookupNeedsAnExistingEnvironmentFile(t *testing.T) {
	if childOpen(t) {
		return
	}
	missing := filepath.Join(t.TempDir(), "missing", native.LibraryFile())
	out, err := inChild(t, t.Name(), "-", native.LibraryEnv+"="+missing)
	if err == nil || !strings.Contains(out, "ISH_NATIVE_LIBRARY="+missing+" is not a file") {
		t.Fatalf("a missing ISH_NATIVE_LIBRARY file must fail and name it: %v\n%s", err, out)
	}
}

func TestLoadFailureCarriesTheLoaderReason(t *testing.T) {
	if childOpen(t) {
		return
	}
	junk := filepath.Join(t.TempDir(), "libjunk.so")
	if err := os.WriteFile(junk, []byte("not a shared library"), 0o644); err != nil {
		t.Fatal(err)
	}
	out, err := inChild(t, t.Name(), junk)
	if err == nil || !strings.Contains(out, "could not load ISH native library: ") || !strings.Contains(out, "libjunk.so") ||
		!strings.Contains(out, "set ISH_NATIVE_LIBRARY or pass the library path") {
		t.Fatalf("want the loader's reason naming the file, got %v\n%s", err, out)
	}
}

// A bare library name goes to the system loader, which searches its library path (DYLD_LIBRARY_PATH on macOS,
// LD_LIBRARY_PATH on Linux, PATH on Windows).
func TestBareLibraryNameResolvesThroughTheSystemSearchPath(t *testing.T) {
	if childOpen(t) {
		return
	}
	lib := nativeLibraryForTest(t)
	searchDir := t.TempDir()
	alias := "libish_core_bare_alias" + filepath.Ext(lib)
	// A copy, not a symlink: creating a symlink needs a privilege on Windows.
	data, err := os.ReadFile(lib)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(searchDir, alias), data, 0o755); err != nil {
		t.Fatal(err)
	}
	searchPath := []string{"DYLD_LIBRARY_PATH=" + searchDir, "LD_LIBRARY_PATH=" + searchDir}
	if runtime.GOOS == "windows" {
		searchPath = append(searchPath, "PATH="+searchDir+string(os.PathListSeparator)+os.Getenv("PATH"))
	}
	if out, err := inChild(t, t.Name(), alias, searchPath...); err != nil {
		t.Fatalf("the bare name was not resolved by the system loader: %v\n%s", err, out)
	}
	if out, err := inChild(t, t.Name(), "libish_core_no_such_library_for_test.so.1"); err == nil ||
		!strings.Contains(out, "libish_core_no_such_library_for_test.so.1") {
		t.Fatalf("a bare name the loader cannot find must fail with its reason: %v\n%s", err, out)
	}
}

// One library per process: a client naming another file than the loaded one fails.
func TestOneLibraryPerProcess(t *testing.T) {
	lib := nativeLibraryForTest(t)
	first, err := ish.NewClient(lib)
	if err != nil {
		t.Fatal(err)
	}
	defer first.Close()
	again, err := ish.NewClient("")
	if err != nil {
		t.Fatalf("a client without a path uses the loaded library: %v", err)
	}
	again.Close()
	other := filepath.Join(t.TempDir(), "libother.so")
	if err := os.WriteFile(other, []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := ish.NewClient(other); err == nil || !strings.Contains(err.Error(), "libish_core is already loaded from") {
		t.Fatalf("a second library must be refused, got %v", err)
	}
}
