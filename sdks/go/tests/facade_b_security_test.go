package tests

import (
	"encoding/base64"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

// TestCoveragePermissionsCheckToolCallAndRemove
func TestFacadeBPermissionsCheckToolCallAndClose(t *testing.T) {
	c := open(t)
	allow, deny, ro := "allow", "deny", []string{"read"}
	manager, err := ish.NewPermissionsManager(c, ish.PermissionsCreateRequest{
		Rules: []ish.PermissionsCreateRequestRulesItem{
			{Paths: []string{"/safe/**"}, Operations: ro, Mode: &allow},
			{Paths: []string{"/vault/**"}, Operations: ro, Mode: &deny},
		},
		DefaultMode: &allow,
	})
	if err != nil {
		t.Fatal(err)
	}
	call := func(path string) (*ish.PermissionsCheckToolCallResponse, error) {
		return manager.CheckToolCall(ish.PermissionsCheckToolCallRequest{
			ToolName: facBStr("read_file"), InputPayload: map[string]any{"path": path}})
	}
	allowed, err := call("/safe/a.txt")
	if err != nil || allowed.Extra["allowed"] != true || allowed.Extra["target"] != "/safe/a.txt" {
		t.Fatalf("allowed=%#v err=%v", allowed, err)
	}
	denied, err := call("/vault/a.txt")
	msg, _ := denied.Extra["message"].(string)
	if err != nil || denied.Extra["allowed"] != false || !strings.Contains(msg, "Access denied") {
		t.Fatalf("denied=%#v err=%v", denied, err)
	}
	// Close removes the handle in Rust, so later checks are rejected.
	if err := manager.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := call("/safe/a.txt"); err == nil {
		t.Fatal("expected invalid handle after Close")
	}
}

// TestCoverageSandboxAssessProfile
func TestFacadeBSandboxAssessProfile(t *testing.T) {
	c := open(t)
	root := t.TempDir()
	sandbox, err := ish.NewSandbox(c, ish.SandboxCreateRequest{RootDir: &root})
	if err != nil {
		t.Fatal(err)
	}
	defer sandbox.Close()
	capabilities := map[string]any{
		"backend": "test-backend", "isolation_level": "process", "read_roots": true, "write_roots": true,
		"deny_network": true, "wall_time_limit": true, "cpu_time_limit": true, "memory_limit": true, "output_limit": true,
	}
	profile := map[string]any{
		"read_roots": []string{root + "/sub/", root + "/sub"}, "write_roots": []string{root},
		"network": "deny", "required_isolation": "process",
		"limits": map[string]any{"wall_time_ms": 1000, "output_bytes": 1024},
	}
	plan, err := sandbox.AssessProfile(ish.SandboxAssessRequest{Profile: profile, Capabilities: capabilities})
	if err != nil || !plan.Accepted || plan.Backend == nil || *plan.Backend != "test-backend" {
		t.Fatalf("plan=%#v err=%v", plan, err)
	}
	roots, _ := plan.Profile["read_roots"].([]any)
	if len(roots) != 1 || roots[0] != root+"/sub" {
		t.Fatalf("Rust should normalize duplicate roots: %v", roots)
	}
	capabilities["output_limit"] = false
	plan, err = sandbox.AssessProfile(ish.SandboxAssessRequest{Profile: profile, Capabilities: capabilities})
	if err != nil || plan.Accepted || !strings.Contains(strings.Join(plan.Unsupported, ","), "output_limit") {
		t.Fatalf("unsupported plan=%#v err=%v", plan, err)
	}
}

// TestMutationSandboxWasmExecuteReturnsExitCode
func TestFacadeBSandboxWasmExecuteReturnsExitCode(t *testing.T) {
	root := t.TempDir()
	sb, err := ish.NewSandbox(open(t), ish.SandboxCreateRequest{RootDir: &root})
	if err != nil {
		t.Fatal(err)
	}
	defer sb.Close()
	wasm := []byte{0, 'a', 's', 'm', 1, 0, 0, 0,
		1, 8, 2, 0x60, 1, 0x7f, 0, 0x60, 0, 0,
		2, 0x24, 1, 22, 'w', 'a', 's', 'i', '_', 's', 'n', 'a', 'p', 's', 'h', 'o', 't', '_', 'p', 'r', 'e', 'v', 'i', 'e', 'w', '1',
		9, 'p', 'r', 'o', 'c', '_', 'e', 'x', 'i', 't', 0, 0,
		3, 2, 1, 1,
		7, 10, 1, 6, '_', 's', 't', 'a', 'r', 't', 0, 1,
		10, 8, 1, 6, 0, 0x41, 7, 0x10, 0, 0x0b}
	res, err := sb.RunWasiModule(ish.SandboxWasmExecuteRequest{ModuleB64: base64.StdEncoding.EncodeToString(wasm)})
	if err != nil {
		t.Fatal(err)
	}
	if res.ExitCode == nil || *res.ExitCode != 7 || res.TimedOut || res.OutputTruncated {
		t.Fatalf("wasi result=%#v", res)
	}
}
