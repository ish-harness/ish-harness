package tests

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func TestFacadeADocumentIndexProjectsRustRetrievalAndHandleLifetime(t *testing.T) {
	c := open(t)
	const source = "service:\n  name: ledger\n  retries: 4\n"
	index, err := ish.NewDocumentIndex(c, ish.DocumentIndexCreateRequest{Source: source})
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
	got, err = index.Search(ish.DocumentIndexSearchRequest{Query: "ledger"})
	contains("ledger", got, err)
	got, err = index.Compare(ish.DocumentIndexCompareRequest{Queries: []ish.DocumentIndexCompareRequestQueriesItem{{Label: "name", Query: "ledger"}}})
	contains("name:", got, err)
	got, err = index.Read(ish.DocumentIndexReadRequest{Path: facAp("service.name")})
	contains("path=service.name\n\"ledger\"", got, err)
	got, err = index.Read(ish.DocumentIndexReadRequest{Full: facAp(true)})
	if err != nil || got != source {
		t.Fatalf("full read = %q (%v)", got, err)
	}
	if _, err := index.Search(ish.DocumentIndexSearchRequest{Query: "ledger", Limit: facAp(int64(-1))}); err == nil || !strings.Contains(err.Error(), "limit must be a non-negative integer") {
		t.Fatalf("invalid search limit error = %v", err)
	}
	stats, err := index.Stats()
	if err != nil || stats.SearchCalls != 2 || stats.FullReadCalls != 1 {
		t.Fatalf("unexpected document stats %+v (%v)", stats, err)
	}
	if err := index.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := index.Stats(); err == nil || !strings.Contains(err.Error(), "Invalid document index handle") {
		t.Fatalf("closed index error = %v", err)
	}
}

// TestMemoryAgentsMdAndSkillCatalog (MemoryStore part) + TestClosedMemoryStoreDelegatesHandleValidationToRust.
func TestFacadeAMemoryStoreAndClosedHandle(t *testing.T) {
	c := open(t)
	ms, err := ish.NewMemoryStore(c, ish.MemoryCreateRequest{DefaultScope: facAp("team")}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := ms.Store(ish.MemoryStoreRequest{Key: "k1", Content: "Shared runbook"}); err != nil {
		t.Fatal(err)
	}
	if got, err := ms.Get(ish.MemoryGetRequest{Key: "k1"}); err != nil || got == nil || *got != "Shared runbook" {
		t.Fatalf("Get: got=%v err=%v", got, err)
	}
	if got, err := ms.Get(ish.MemoryGetRequest{Key: "absent"}); err != nil || got != nil {
		t.Fatalf("Get missing: got=%v err=%v", got, err)
	}
	if err := ms.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := ms.Get(ish.MemoryGetRequest{Key: "key"}); err == nil || !strings.Contains(err.Error(), "Invalid memory handle") {
		t.Fatalf("closed handle should be rejected by Rust, got %v", err)
	}
}

// TestMutationMemory (Store/Clear/Get part of the mutation test).
func TestFacadeAMemoryStoreClear(t *testing.T) {
	c := open(t)
	mem, err := ish.NewMemoryStore(c, ish.MemoryCreateRequest{DefaultScope: facAp("team")}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer mem.Close()
	if err := mem.Store(ish.MemoryStoreRequest{Key: "k", Content: "v"}); err != nil {
		t.Fatal(err)
	}
	if err := mem.Clear(); err != nil {
		t.Fatal(err)
	}
	if got, err := mem.Get(ish.MemoryGetRequest{Key: "k"}); err != nil || got != nil {
		t.Fatalf("memory not cleared: %v %v", got, err)
	}
}

func TestFacadeAMemoryStorePreservesExplicitEmptyDefaultScope(t *testing.T) {
	c := open(t)
	store, err := ish.NewMemoryStore(c, ish.MemoryCreateRequest{DefaultScope: facAp("")}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if err := store.Store(ish.MemoryStoreRequest{Key: "empty-scope", Content: "content"}); err != nil {
		t.Fatal(err)
	}
	results, err := store.Search(ish.MemorySearchRequest{Query: "content"})
	if err != nil {
		t.Fatal(err)
	}
	if len(results.Results) != 1 || results.Results[0].Scope != "" {
		t.Fatalf("explicit empty default scope was replaced by a Rust default: %+v", results.Results)
	}
	// Scope unset on create falls back to Rust's own default.
	d, err := ish.NewMemoryStore(c, ish.MemoryCreateRequest{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer d.Close()
	if err := d.Store(ish.MemoryStoreRequest{Key: "k", Content: "content"}); err != nil {
		t.Fatal(err)
	}
	r, err := d.Search(ish.MemorySearchRequest{Query: "content"})
	t.Logf("omitted default_scope -> results=%+v err=%v", r, err)
}

// TestMemoryAgentsMdAndSkillCatalog (SkillCatalog part), coverage list/deactivate/transition, mutation prompt.
func TestFacadeASkillCatalogRegisterListPrompt(t *testing.T) {
	c := open(t)
	sc, err := ish.NewSkillCatalog(c)
	if err != nil {
		t.Fatal(err)
	}
	defer sc.Close()
	if err := sc.Register(ish.SkillsRegisterRequest{Name: facAp("review-skill"), Description: facAp("Reviews code"), Content: facAp("Check errors")}); err != nil {
		t.Fatal(err)
	}
	if ref, err := sc.Get(ish.SkillsGetRequest{Name: "missing", FilePath: facAp("references/a.md")}); err != nil || ref != nil {
		t.Fatalf("a reference of an unknown skill is the nil Rust answers: %v %v", ref, err)
	}
	prompt, err := sc.GetCatalogPrompt(ish.SkillsPromptRequest{})
	if err != nil || !strings.Contains(prompt, "review-skill") || !strings.Contains(prompt, "Reviews code") {
		t.Fatalf("prompt=%q err=%v", prompt, err)
	}
	for _, n := range []string{"deploy", "triage"} {
		if err := sc.Register(ish.SkillsRegisterRequest{Name: facAp(n), Description: facAp(n + " skill"), Content: facAp("Instructions for " + n)}); err != nil {
			t.Fatal(err)
		}
	}
	entries, err := sc.List()
	if err != nil || len(entries) != 3 {
		t.Fatalf("entries=%#v err=%v", entries, err)
	}
	found := map[string]string{}
	for _, e := range entries {
		if len(e) < 2 {
			t.Fatalf("entry shape: %#v", e)
		}
		found[e[0]] = e[1]
	}
	if found["deploy"] != "deploy skill" {
		t.Fatalf("descriptions=%#v", found)
	}
}

func TestFacadeASkillCatalogAddSearchPath(t *testing.T) {
	c := open(t)
	sc, err := ish.NewSkillCatalog(c)
	if err != nil {
		t.Fatal(err)
	}
	defer sc.Close()
	dir := t.TempDir()
	skillDir := filepath.Join(dir, "disk-skill")
	if err := os.MkdirAll(skillDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(skillDir, "SKILL.md"), []byte("---\nname: disk-skill\ndescription: From disk\n---\nBody\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	res, err := sc.AddSearchPath(ish.SkillsAddSearchPathRequest{Path: &dir})
	if err != nil || len(res.Loaded) != 1 || res.Loaded[0] != "disk-skill" {
		t.Fatalf("res=%#v err=%v", res, err)
	}
}

func TestFacadeASkillCatalogDeactivateAndTransition(t *testing.T) {
	c := open(t)
	catalog, err := ish.NewSkillCatalog(c)
	if err != nil {
		t.Fatal(err)
	}
	defer catalog.Close()
	for _, name := range []string{"review", "deploy", "triage"} {
		if err := catalog.Register(ish.SkillsRegisterRequest{Name: facAp(name), Description: facAp(name + " skill"), Content: facAp("Instructions for " + name)}); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := catalog.Activate(ish.SkillsActivateRequest{Name: "review"}); err != nil {
		t.Fatal(err)
	}
	if _, err := catalog.Activate(ish.SkillsActivateRequest{Name: "deploy"}); err != nil {
		t.Fatal(err)
	}
	remaining, err := catalog.Deactivate(ish.SkillsDeactivateRequest{Name: "review"})
	if err != nil || len(remaining) != 1 || remaining[0] != "deploy" {
		t.Fatalf("remaining=%v err=%v", remaining, err)
	}
	transition, err := catalog.ActivationTransition(ish.SkillsActivationTransitionRequest{
		ActiveSkills: []string{"review", "deploy"}, SkillName: "triage", MaxActive: facAp(int64(2)),
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(transition.ActiveSkills) != 2 || len(transition.Evicted) != 1 || transition.Evicted[0] != "review" {
		t.Fatalf("transition=%#v", transition)
	}
	if transition.ActiveSkills[len(transition.ActiveSkills)-1] != "triage" {
		t.Fatalf("newest skill should be last: %#v", transition)
	}
}

func TestFacadeASkillActivationFormatUsesRustDefault(t *testing.T) {
	c := open(t)
	catalog, err := ish.NewSkillCatalog(c)
	if err != nil {
		t.Fatal(err)
	}
	defer catalog.Close()
	def, err := catalog.FormatActivation(ish.SkillsActivationFormatRequest{Name: facAp("review"), Content: facAp("Review instructions")})
	if err != nil || def.PromptBlock == "" || !strings.Contains(def.PromptBlock, "Review instructions") {
		t.Fatalf("Rust default include_content=true was not applied: %#v err=%v", def, err)
	}
	off, err := catalog.FormatActivation(ish.SkillsActivationFormatRequest{Name: facAp("review"), Content: facAp("Review instructions"), IncludeContent: facAp(false)})
	if err != nil || off.PromptBlock != "" {
		t.Fatalf("explicit include_content=false was ignored: %#v err=%v", off, err)
	}
}
