package ish

import (
	"strings"
	"testing"
)

func TestDocumentIndexProjectsRustRetrievalAndHandleLifetime(t *testing.T) {
	client := testClient(t)
	const source = "service:\n  name: ledger\n  retries: 4\n"
	index, err := NewDocumentIndex(client, source)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = index.Close() })

	contains := func(want, got string, err error) {
		t.Helper()
		if err != nil || !strings.Contains(got, want) {
			t.Fatalf("want output containing %q, got %q (%v)", want, got, err)
		}
	}
	got, err := index.Inspect()
	contains("format=yaml", got, err)
	got, err = index.Search("ledger", nil)
	contains("ledger", got, err)
	got, err = index.Compare([]DocumentQuery{{Label: "name", Query: "ledger"}}, nil)
	contains("name:", got, err)
	got, err = index.Read(DocumentReadOptions{Path: "service.name"})
	contains("path=service.name\n\"ledger\"", got, err)
	full := true
	got, err = index.Read(DocumentReadOptions{Full: &full})
	if err != nil || got != source {
		t.Fatalf("full read = %q (%v)", got, err)
	}
	invalidLimit := -1
	if _, err := index.Search("ledger", &invalidLimit); err == nil || !strings.Contains(err.Error(), "limit must be a non-negative integer") {
		t.Fatalf("invalid search limit error = %v", err)
	}
	stats, err := index.Stats()
	if err != nil || toInt64(stats["search_calls"]) != 2 || toInt64(stats["full_read_calls"]) != 1 {
		t.Fatalf("unexpected document stats %v (%v)", stats, err)
	}
	if err := index.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := index.Stats(); err == nil || !strings.Contains(err.Error(), "Invalid document index handle") {
		t.Fatalf("closed index error = %v", err)
	}
}

func TestContextStoreBlackboardToolsUsesTheRustDescriptorFilter(t *testing.T) {
	context, err := NewContextStore(testClient(t), "")
	if err != nil {
		t.Fatal(err)
	}
	defer context.Close()
	tools, err := context.BlackboardTools("", "manual")
	if err != nil || len(tools) != 1 || tools[0].Name != "blackboard" {
		t.Fatalf("unexpected blackboard-only tools %v (%v)", tools, err)
	}
}
