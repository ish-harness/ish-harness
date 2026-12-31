package tests

import (
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func TestStorageCreatorIgnoresFilePath(t *testing.T) {
	load(t)
	capacity := 8
	store, err := ish.NewPersistence(ish.PersistenceOptions{
		Path: "missing-directory/ignored.db", Capacity: &capacity,
		Storage: func(types.StorageRequest) (any, error) { return nil, nil },
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := store.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestCreatorMemberOfClosedSandbox(t *testing.T) {
	load(t)
	dir := t.TempDir()
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: &dir})
	if err != nil {
		t.Fatal(err)
	}
	root, err := sandbox.GetRootDir()
	if err != nil || root == nil {
		t.Fatalf("root = %v, error = %v", root, err)
	}
	if err := sandbox.Close(); err != nil {
		t.Fatal(err)
	}
	_, err = sandbox.GetRootDir()
	if code := codeOf(t, err); code != "handle_closed" {
		t.Fatalf("code = %s", code)
	}
}
