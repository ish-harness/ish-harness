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
