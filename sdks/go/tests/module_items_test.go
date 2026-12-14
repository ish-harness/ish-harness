package tests

// Module items: FilesystemTools, ResolvePersistence and the New<Type> primitive factories.

import (
	"context"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func TestModuleFilesystemToolsBindRustToolsToASandbox(t *testing.T) {
	dir := t.TempDir()
	sandbox, err := ish.NewLocalSandbox(&dir, nil, nil, nil, nil, nil, nil, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer sandbox.Close()
	toolSet, err := ish.FilesystemTools(sandbox, nil)
	if err != nil {
		t.Fatal(err)
	}
	tools := toolSet.Tools()
	names := toolNames(t, tools)
	if !slices.Contains(names, "read_file") || slices.Contains(names, "eval_code") {
		t.Fatalf("tools %v", names)
	}
	for _, tool := range tools {
		base, _ := tool["base_payload"].(map[string]any)
		if base == nil || base["handle"] == nil || tool["operation"] == nil {
			t.Fatalf("tool %v is not a Rust operation tool bound to the sandbox", tool["name"])
		}
	}
	// closing the tool set leaves a sandbox the caller passed open
	if err := toolSet.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := sandbox.Ls(nil); err != nil {
		t.Fatalf("the caller's sandbox was closed: %v", err)
	}
	fromRoot, err := ish.FilesystemTools(nil, &dir)
	if err != nil || len(fromRoot.Tools()) != len(tools) {
		t.Fatalf("root tools err=%v", err)
	}
	fromRoot.Close()
	if _, err := ish.FilesystemTools(42, nil); err == nil {
		t.Fatal("an int is not a sandbox")
	}
}

func TestModuleFilesystemToolsOwnTheSandboxTheyOpenForAPath(t *testing.T) {
	c := open(t)
	toolSet, err := ish.FilesystemTools(t.TempDir(), nil)
	if err != nil {
		t.Fatal(err)
	}
	handle := toolSet.Tools()[0]["base_payload"].(map[string]any)["handle"].(string)
	if _, err := c.SandboxLs(ish.SandboxLsRequest{Handle: handle}); err != nil {
		t.Fatalf("the owned sandbox is open: %v", err)
	}
	if err := toolSet.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := c.SandboxLs(ish.SandboxLsRequest{Handle: handle}); err == nil {
		t.Fatal("closing the tool set closes the sandbox it opened")
	}
	if err := toolSet.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestModuleResolvePersistenceOpensOrReturnsAStore(t *testing.T) {
	memory := ish.PersistenceResolveRequestModeMemory
	opened, err := ish.ResolvePersistence(nil, nil, nil, &memory, nil, nil)
	if err != nil || opened == nil {
		t.Fatalf("opened=%v err=%v", opened, err)
	}
	defer opened.Close()
	same, err := ish.ResolvePersistence(opened, nil, nil, nil, nil, nil)
	if err != nil || same != opened {
		t.Fatalf("an open store is returned as it is: %v %v", same, err)
	}
	path := filepath.Join(t.TempDir(), "store.db")
	file, err := ish.ResolvePersistence(path, nil, nil, nil, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	if _, err := os.Stat(path); err != nil {
		t.Fatalf("store file: %v", err)
	}
	if _, err := ish.ResolvePersistence("postgres://db/x", nil, nil, nil, nil, nil); err == nil {
		t.Fatal("Rust refuses other backends")
	}
}

func TestModuleResolvePersistenceLeavesTheKindOfTheArgumentToRust(t *testing.T) {
	_, err := ish.ResolvePersistence(42, nil, nil, nil, nil, nil)
	if err == nil || !strings.Contains(err.Error(), "persistence must be null, a path string or a PersistenceStore") {
		t.Fatalf("Rust's refusal expected, got %v", err)
	}
}

func TestModuleNewToolIsTheToolFactory(t *testing.T) {
	tool, err := ish.NewTool("echo", ish.ToolFunc(func(ctx context.Context, arguments map[string]any) (any, error) {
		return arguments, nil
	}), map[string]any{"description": "Echo."})
	if err != nil || tool == nil {
		t.Fatalf("tool=%v err=%v", tool, err)
	}
}
