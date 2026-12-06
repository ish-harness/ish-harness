package ish

import (
	"encoding/json"
	"errors"
	"sync"
)

// ContextStore wraps Rust-owned pass-by-reference context storage and document retrieval.
type ContextStore struct {
	client     *IshClient
	handle     string
	storageDir string
	mu         sync.RWMutex
	closed     bool
}

// NewContextStore creates a new ContextStore backed by Rust context.create (and optional storage_dir).
func NewContextStore(client *IshClient, storageDir string) (*ContextStore, error) {
	return newContextStore(client, storageDir, nil, "")
}

// NewContextStoreWithPersistence creates a ContextStore whose portable entries
// are persisted by Rust through the supplied PersistenceStore and namespace.
func NewContextStoreWithPersistence(client *IshClient, storageDir string, persistence *PersistenceStore, namespace string) (*ContextStore, error) {
	return newContextStore(client, storageDir, persistence, namespace)
}

func newContextStore(client *IshClient, storageDir string, persistence *PersistenceStore, namespace string) (*ContextStore, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	durableArgs, err := durableStateArgs(client, persistence, namespace)
	if err != nil {
		return nil, err
	}
	resolvedStorage := ""
	if storageDir != "" {
		res, err := client.Invoke("context.storage.create", map[string]any{"storage_dir": storageDir})
		if err != nil {
			return nil, err
		}
		resolvedStorage, _ = res["path"].(string)
	}
	created, err := client.Invoke("context.create", durableArgs)
	if err != nil {
		return nil, err
	}
	handle, _ := created["handle"].(string)
	if handle == "" {
		return nil, errors.New("Rust did not return a context handle")
	}
	return &ContextStore{
		client:     client,
		handle:     handle,
		storageDir: resolvedStorage,
	}, nil
}

// Handle returns the underlying Rust context handle identifier.
func (s *ContextStore) Handle() (string, error) {
	return s.handle, nil
}

// Set stores a value in the context store with default author/description.
func (s *ContextStore) Set(key string, value any) (uint64, error) {
	return s.SetWithRevision(key, value, nil, "", "", nil)
}

// SetWithRevision stores a JSON value in Rust.
func (s *ContextStore) SetWithRevision(key string, value any, expectedRev *uint64, author string, description string, timestamp *float64) (uint64, error) {
	payload := map[string]any{
		"handle": s.handle,
		"key":    key,
		"value":  value,
	}
	if author != "" {
		payload["author"] = author
	}
	if description != "" {
		payload["description"] = description
	}
	if timestamp != nil {
		payload["timestamp"] = *timestamp
	}
	if expectedRev != nil {
		payload["expected_rev"] = *expectedRev
	}
	res, err := s.client.Invoke("context.set", payload)
	if err != nil {
		return 0, err
	}
	return toUint64(res["revision"]), nil
}

// Get fetches a context entry record from Rust (returns found=false if missing).
func (s *ContextStore) Get(key string) (map[string]any, bool, error) {
	res, err := s.client.Invoke("context.get", map[string]any{"handle": s.handle, "key": key})
	if err != nil {
		return nil, false, err
	}
	entry, _ := res["entry"].(map[string]any)
	if entry == nil {
		return nil, false, nil
	}
	return entry, true, nil
}

// Has checks whether a key exists in Rust context.
func (s *ContextStore) Has(key string) (bool, error) {
	res, err := s.client.Invoke("context.has", map[string]any{"handle": s.handle, "key": key})
	if err != nil {
		return false, err
	}
	exists, _ := res["exists"].(bool)
	return exists, nil
}

// Delete removes a Rust context entry.
func (s *ContextStore) Delete(key string, expectedRev ...uint64) (bool, error) {
	payload := map[string]any{"handle": s.handle, "key": key}
	if len(expectedRev) == 1 {
		payload["expected_rev"] = expectedRev[0]
	} else if len(expectedRev) > 1 {
		// Preserve the caller's full value for Rust's scalar validator instead
		// of choosing one revision in the Go wrapper.
		payload["expected_rev"] = expectedRev
	}
	res, err := s.client.Invoke("context.delete", payload)
	if err != nil {
		return false, err
	}
	deleted, _ := res["deleted"].(bool)
	return deleted, nil
}

// List returns Rust-owned context entries.
func (s *ContextStore) List() ([]map[string]any, error) {
	res, err := s.client.Invoke("context.list", map[string]any{"handle": s.handle})
	if err != nil {
		return nil, err
	}
	return toMapSlice(res["entries"]), nil
}

// Prompt renders the Rust-owned context summary block.
func (s *ContextStore) Prompt() (string, error) {
	res, err := s.client.Invoke("context.prompt", map[string]any{"handle": s.handle})
	if err != nil {
		return "", err
	}
	prompt, _ := res["prompt"].(string)
	return prompt, nil
}

// InspectDocument returns a structural overview of a stored document.
func (s *ContextStore) InspectDocument(key string) (string, error) {
	return s.documentCall("context.document.inspect", map[string]any{"key": key})
}

// SearchDocument searches indexed passages of a stored document.
func (s *ContextStore) SearchDocument(key string, query string, limit int) (string, error) {
	return s.documentCall("context.document.search", map[string]any{"key": key, "query": query, "limit": limit})
}

// DocumentQuery specifies a labeled comparison search query.
type DocumentQuery struct {
	Label string `json:"label"`
	Query string `json:"query"`
}

// CompareDocument runs labeled search queries side by side.
func (s *ContextStore) CompareDocument(key string, queries []DocumentQuery, limitEach int) (string, error) {
	return s.documentCall("context.document.compare", map[string]any{"key": key, "queries": queries, "limit_each": limitEach})
}

// ReadDocument reads lines or structured paths from a document.
func (s *ContextStore) ReadDocument(key string, startLine int, endLine *int, path string, full bool) (string, error) {
	payload := map[string]any{"key": key, "start_line": startLine, "full": full}
	if endLine != nil {
		payload["end_line"] = *endLine
	}
	if path != "" {
		payload["path"] = path
	}
	return s.documentCall("context.document.read", payload)
}

// DocumentStats returns retrieval statistics for a document.
func (s *ContextStore) DocumentStats(key string) (map[string]any, error) {
	return s.client.Invoke("context.document.stats", map[string]any{"handle": s.handle, "key": key})
}

// ReadLines returns a bounded 1-indexed line slice from context.
func (s *ContextStore) ReadLines(key string, startLine *int, endLine *int) (any, error) {
	payload := map[string]any{"handle": s.handle, "key": key}
	if startLine != nil {
		payload["start_line"] = *startLine
	}
	if endLine != nil {
		payload["end_line"] = *endLine
	}
	res, err := s.client.Invoke("context.read_lines", payload)
	if err != nil {
		return nil, err
	}
	return res["slice"], nil
}

// ReadBytes returns a bounded byte slice from context.
func (s *ContextStore) ReadBytes(key string, offset *int, limit *int) (any, error) {
	payload := map[string]any{"handle": s.handle, "key": key}
	if offset != nil {
		payload["offset"] = *offset
	}
	if limit != nil {
		payload["limit"] = *limit
	}
	res, err := s.client.Invoke("context.read_bytes", payload)
	if err != nil {
		return nil, err
	}
	return res["slice"], nil
}

// ReadFormattedSlice returns numbered lines using context.read_formatted.
func (s *ContextStore) ReadFormattedSlice(key string, startLine int, endLine *int) (string, error) {
	payload := map[string]any{"key": key, "start_line": startLine}
	if endLine != nil {
		payload["end_line"] = *endLine
	}
	return s.documentCall("context.read_formatted", payload)
}

// SearchFormatted searches matching lines using context.search_formatted.
func (s *ContextStore) SearchFormatted(key string, query string, useRegex bool, maxMatches int) (string, error) {
	return s.documentCall("context.search_formatted", map[string]any{
		"key": key, "query": query, "use_regex": useRegex, "max_matches": maxMatches,
	})
}

// ListFormatted returns a compact summary of context entries.
func (s *ContextStore) ListFormatted() (string, error) {
	return s.documentCall("context.list_formatted", map[string]any{})
}

// Grep searches a context entry with regex/context lines.
func (s *ContextStore) Grep(key string, pattern string, contextLines int, maxMatches int) ([]any, error) {
	res, err := s.client.Invoke("context.grep", map[string]any{
		"handle": s.handle, "key": key, "pattern": pattern, "context_lines": contextLines, "max_matches": maxMatches,
	})
	if err != nil {
		return nil, err
	}
	items, _ := res["matches"].([]any)
	return items, nil
}

// Append appends text content to an existing entry with optional optimistic locking.
func (s *ContextStore) Append(key string, content string, author string, expectedRev *uint64) (uint64, error) {
	payload := map[string]any{"handle": s.handle, "key": key, "content": content}
	if author != "" {
		payload["author"] = author
	}
	if expectedRev != nil {
		payload["expected_rev"] = *expectedRev
	}
	res, err := s.client.Invoke("context.append", payload)
	if err != nil {
		return 0, err
	}
	return toUint64(res["revision"]), nil
}

// ReplaceLines replaces a range of lines in an entry.
func (s *ContextStore) ReplaceLines(key string, startLine int, endLine int, replacement string, author string, expectedRev *uint64) (uint64, error) {
	payload := map[string]any{
		"handle": s.handle, "key": key, "start_line": startLine, "end_line": endLine,
		"replacement": replacement,
	}
	if author != "" {
		payload["author"] = author
	}
	if expectedRev != nil {
		payload["expected_rev"] = *expectedRev
	}
	res, err := s.client.Invoke("context.replace_lines", payload)
	if err != nil {
		return 0, err
	}
	return toUint64(res["revision"]), nil
}

// ListSections lists Markdown/structural headings for a document.
func (s *ContextStore) ListSections(key string) (string, error) {
	return s.documentCall("context.sections", map[string]any{"key": key})
}

// Section reads a selected document section.
func (s *ContextStore) Section(key string, heading string, maxDepth *int, index *int) (string, error) {
	payload := map[string]any{"key": key, "heading": heading}
	if maxDepth != nil {
		payload["max_depth"] = *maxDepth
	}
	if index != nil {
		payload["index"] = *index
	}
	return s.documentCall("context.section", payload)
}

// Project extracts a JSON/YAML path from a structured document.
func (s *ContextStore) Project(key string, path string) (string, error) {
	return s.documentCall("context.project", map[string]any{"key": key, "path": path})
}

// Patch updates a JSON/YAML path within a context entry.
func (s *ContextStore) Patch(key string, path string, content any, author string, expectedRev *uint64) (uint64, error) {
	payload := map[string]any{"handle": s.handle, "key": key, "path": path, "content": content}
	if author != "" {
		payload["author"] = author
	}
	if expectedRev != nil {
		payload["expected_rev"] = *expectedRev
	}
	res, err := s.client.Invoke("context.patch", payload)
	if err != nil {
		return 0, err
	}
	return toUint64(res["revision"]), nil
}

// CheckStoragePath validates a relative artifact filename against storage_dir.
func (s *ContextStore) CheckStoragePath(filename string) (string, error) {
	res, err := s.client.Invoke("context.check_storage_path", map[string]any{"storage_dir": s.storageDir, "filename": filename})
	if err != nil {
		return "", err
	}
	p, _ := res["path"].(string)
	return p, nil
}

// WriteFile writes an artifact file under storage_dir.
func (s *ContextStore) WriteFile(filename string, content string) (string, error) {
	res, err := s.client.Invoke("context.file.write", map[string]any{"storage_dir": s.storageDir, "filename": filename, "content": content})
	if err != nil {
		return "", err
	}
	p, _ := res["path"].(string)
	return p, nil
}

// ReadFile reads an artifact file under storage_dir.
func (s *ContextStore) ReadFile(filename string) (string, error) {
	res, err := s.client.Invoke("context.file.read", map[string]any{"storage_dir": s.storageDir, "filename": filename})
	if err != nil {
		return "", err
	}
	out, _ := res["content"].(string)
	return out, nil
}

// AgentTools returns Rust-generated context/blackboard tools for an agent run.
func (s *ContextStore) AgentTools(agentName string, defaultKey string) ([]AgentTool, error) {
	return s.agentTools(agentName, defaultKey, false)
}

// BlackboardTools returns the Rust-generated progressive Blackboard descriptor.
func (s *ContextStore) BlackboardTools(agentName string, defaultKey string) ([]AgentTool, error) {
	return s.agentTools(agentName, defaultKey, true)
}

func (s *ContextStore) agentTools(agentName string, defaultKey string, blackboardOnly bool) ([]AgentTool, error) {
	payload := map[string]any{"handle": s.handle}
	if blackboardOnly {
		payload["blackboard_only"] = true
	}
	if agentName != "" {
		payload["agent_name"] = agentName
	}
	if defaultKey != "" {
		payload["default_key"] = defaultKey
	}
	if s.storageDir != "" {
		payload["storage_dir"] = s.storageDir
	}
	res, err := s.client.Invoke("context.agent_tools", payload)
	if err != nil {
		return nil, err
	}
	return decodeAgentTools(res["tools"])
}

// Clear empties all context entries.
func (s *ContextStore) Clear() error {
	_, err := s.client.Invoke("context.clear", map[string]any{"handle": s.handle})
	return err
}

// Close releases the underlying Rust context handle.
func (s *ContextStore) Close() error {
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return nil
	}
	s.closed = true
	s.mu.Unlock()
	_, err := s.client.Invoke("handle.close", map[string]any{"handle": s.handle})
	return err
}

func (s *ContextStore) documentCall(operation string, payload map[string]any) (string, error) {
	payload["handle"] = s.handle
	res, err := s.client.Invoke(operation, payload)
	if err != nil {
		return "", err
	}
	out, _ := res["output"].(string)
	return out, nil
}

// Bm25Hit represents a scored BM25 search hit paired with Rust-stored metadata.
type Bm25Hit struct {
	DocumentID int
	Score      float64
	Metadata   any
}

// BM25Index wraps Rust's bm25.* operations; corpus and metadata state live in Rust.
type BM25Index struct {
	client *IshClient
	handle string
	closed bool
}

// NewBM25Index creates a Rust BM25 index handle.
func NewBM25Index(client *IshClient, k1 float64, b float64) (*BM25Index, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	res, err := client.Invoke("bm25.create", map[string]any{"k1": k1, "b": b})
	if err != nil {
		return nil, err
	}
	h, _ := res["handle"].(string)
	if h == "" {
		return nil, errors.New("Rust did not return a BM25 handle")
	}
	return &BM25Index{client: client, handle: h}, nil
}

func (idx *BM25Index) DocumentCount() (int, error) {
	res, err := idx.client.Invoke("bm25.num_docs", map[string]any{"handle": idx.handle})
	if err != nil {
		return 0, err
	}
	return int(toInt64(res["num_docs"])), nil
}

func (idx *BM25Index) Tokenize(text string) ([]string, error) {
	res, err := idx.client.Invoke("bm25.tokenize", map[string]any{"text": text})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["tokens"]), nil
}

func (idx *BM25Index) AddDocument(text string, metadata any) (int, error) {
	res, err := idx.client.Invoke("bm25.add", map[string]any{"handle": idx.handle, "text": text, "metadata": metadata})
	if err != nil {
		return 0, err
	}
	id := int(toInt64(res["doc_id"]))
	return id, nil
}

func (idx *BM25Index) Search(query string, topK int) ([]Bm25Hit, error) {
	res, err := idx.client.Invoke("bm25.search", map[string]any{"handle": idx.handle, "query": query, "top_k": topK})
	if err != nil {
		return nil, err
	}
	raw := toMapSlice(res["results"])
	hits := make([]Bm25Hit, 0, len(raw))
	for _, r := range raw {
		id := int(toInt64(r["doc_id"]))
		hits = append(hits, Bm25Hit{
			DocumentID: id,
			Score:      toFloat64(r["score"]),
			Metadata:   r["metadata"],
		})
	}
	return hits, nil
}

func (idx *BM25Index) Close() error {
	if idx.closed {
		return nil
	}
	idx.closed = true
	_, err := idx.client.Invoke("handle.close", map[string]any{"handle": idx.handle})
	return err
}

// LwwScratchpad wraps Rust's scratchpad.* CRDT operations.
type LwwScratchpad struct {
	client *IshClient
	handle string
	closed bool
}

func NewLwwScratchpad(client *IshClient, nodeID string) (*LwwScratchpad, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	args := map[string]any{}
	if nodeID != "" {
		args["node_id"] = nodeID
	}
	res, err := client.Invoke("scratchpad.create", args)
	if err != nil {
		return nil, err
	}
	return &LwwScratchpad{client: client, handle: res["handle"].(string)}, nil
}

func (p *LwwScratchpad) Set(key string, value any, timestamp *float64) error {
	payload := map[string]any{"handle": p.handle, "key": key, "value": value}
	if timestamp != nil {
		payload["timestamp"] = *timestamp
	}
	_, err := p.client.Invoke("scratchpad.set", payload)
	return err
}

func (p *LwwScratchpad) Get(key string) (any, error) {
	res, err := p.client.Invoke("scratchpad.get", map[string]any{"handle": p.handle, "key": key})
	if err != nil {
		return nil, err
	}
	return res["value"], nil
}

func (p *LwwScratchpad) Export() (map[string]any, error) {
	return p.client.Invoke("scratchpad.export", map[string]any{"handle": p.handle})
}

func (p *LwwScratchpad) Merge(entries map[string]any) (int, error) {
	res, err := p.client.Invoke("scratchpad.merge", map[string]any{"handle": p.handle, "entries": entries})
	if err != nil {
		return 0, err
	}
	return int(toInt64(res["merged"])), nil
}

func (p *LwwScratchpad) Close() error {
	if p.closed {
		return nil
	}
	p.closed = true
	_, err := p.client.Invoke("handle.close", map[string]any{"handle": p.handle})
	return err
}

// MemoryEntry represents a single item returned from MemoryStore.Search.
type MemoryEntry struct {
	Scope   string
	Key     string
	Content string
}

// MemorySearchResult bundles matched entries and the rendered prompt block.
type MemorySearchResult struct {
	Entries     []MemoryEntry
	PromptBlock string
}

// MemoryStore wraps Rust's scoped memory operations.
type MemoryStore struct {
	client *IshClient
	handle string
	closed bool
}

func NewMemoryStore(client *IshClient, defaultScope string) (*MemoryStore, error) {
	return newMemoryStore(client, defaultScope, nil, "")
}

// NewMemoryStoreWithPersistence creates a MemoryStore whose entries are
// persisted by Rust through the supplied PersistenceStore and namespace.
func NewMemoryStoreWithPersistence(client *IshClient, defaultScope string, persistence *PersistenceStore, namespace string) (*MemoryStore, error) {
	return newMemoryStore(client, defaultScope, persistence, namespace)
}

func newMemoryStore(client *IshClient, defaultScope string, persistence *PersistenceStore, namespace string) (*MemoryStore, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	durableArgs, err := durableStateArgs(client, persistence, namespace)
	if err != nil {
		return nil, err
	}
	payload := map[string]any{"default_scope": defaultScope}
	for key, value := range durableArgs {
		payload[key] = value
	}
	res, err := client.Invoke("memory.create", payload)
	if err != nil {
		return nil, err
	}
	return &MemoryStore{client: client, handle: res["handle"].(string)}, nil
}

func durableStateArgs(client *IshClient, persistence *PersistenceStore, namespace string) (map[string]any, error) {
	payload := map[string]any{}
	if namespace != "" || persistence != nil {
		payload["namespace"] = namespace
	}
	if persistence == nil {
		return payload, nil
	}
	if persistence.client != client {
		return nil, errors.New("PersistenceStore belongs to a different IshClient")
	}
	payload["persistence_handle"] = persistence.Handle
	return payload, nil
}

func (m *MemoryStore) Store(key string, content string, scope string) error {
	payload := map[string]any{"handle": m.handle, "key": key, "content": content}
	if scope != "" {
		payload["scope"] = scope
	}
	_, err := m.client.Invoke("memory.store", payload)
	return err
}

func (m *MemoryStore) Get(key string, scope string) (*string, error) {
	payload := map[string]any{"handle": m.handle, "key": key}
	if scope != "" {
		payload["scope"] = scope
	}
	res, err := m.client.Invoke("memory.get", payload)
	if err != nil {
		return nil, err
	}
	s, ok := res["value"].(string)
	if !ok || res["value"] == nil {
		return nil, nil
	}
	return &s, nil
}

func (m *MemoryStore) Search(query string, scope string) (MemorySearchResult, error) {
	payload := map[string]any{"handle": m.handle, "query": query}
	if scope != "" {
		payload["scope"] = scope
	}
	res, err := m.client.Invoke("memory.search", payload)
	if err != nil {
		return MemorySearchResult{}, err
	}
	rows := toMapSlice(res["results"])
	entries := make([]MemoryEntry, 0, len(rows))
	for _, r := range rows {
		entries = append(entries, MemoryEntry{
			Scope:   asString(r["scope"]),
			Key:     asString(r["key"]),
			Content: asString(r["content"]),
		})
	}
	return MemorySearchResult{
		Entries:     entries,
		PromptBlock: asString(res["prompt_block"]),
	}, nil
}

func (m *MemoryStore) RecallFormatted(query string, scope string) (string, error) {
	payload := map[string]any{"handle": m.handle, "query": query}
	if scope != "" {
		payload["scope"] = scope
	}
	res, err := m.client.Invoke("memory.recall", payload)
	if err != nil {
		return "", err
	}
	return asString(res["text"]), nil
}

func (m *MemoryStore) GetSystemPromptBlock() (string, error) {
	res, err := m.client.Invoke("memory.prompt", map[string]any{"handle": m.handle})
	if err != nil {
		return "", err
	}
	return asString(res["prompt_block"]), nil
}

func (m *MemoryStore) AgentTools() ([]AgentTool, error) {
	res, err := m.client.Invoke("memory.agent_tools", map[string]any{"handle": m.handle})
	if err != nil {
		return nil, err
	}
	return decodeAgentTools(res["tools"])
}

func (m *MemoryStore) Clear() error {
	_, err := m.client.Invoke("memory.clear", map[string]any{"handle": m.handle})
	return err
}

func (m *MemoryStore) Close() error {
	if m.closed {
		return nil
	}
	m.closed = true
	_, err := m.client.Invoke("handle.close", map[string]any{"handle": m.handle})
	return err
}

// AgentsMdMemory wraps Rust's agents_md.* file memory operations.
type AgentsMdMemory struct {
	client *IshClient
	handle string
	closed bool
}

func NewAgentsMdMemory(client *IshClient, path string) (*AgentsMdMemory, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	options := map[string]any{}
	if path != "" {
		options["path"] = path
	}
	res, err := client.Invoke("agents_md.create", options)
	if err != nil {
		return nil, err
	}
	return &AgentsMdMemory{client: client, handle: res["handle"].(string)}, nil
}

func (a *AgentsMdMemory) Load() (string, error) {
	res, err := a.client.Invoke("agents_md.load", map[string]any{"handle": a.handle})
	if err != nil {
		return "", err
	}
	return asString(res["content"]), nil
}

func (a *AgentsMdMemory) Append(content string) error {
	_, err := a.client.Invoke("agents_md.append", map[string]any{"handle": a.handle, "content": content})
	return err
}

func (a *AgentsMdMemory) AppendPitfall(pitfall string, context string) error {
	_, err := a.client.Invoke("agents_md.append_pitfall", map[string]any{"handle": a.handle, "pitfall": pitfall, "context": context})
	return err
}

func (a *AgentsMdMemory) Close() error {
	if a.closed {
		return nil
	}
	a.closed = true
	_, err := a.client.Invoke("handle.close", map[string]any{"handle": a.handle})
	return err
}

// SkillEntry describes a registered skill name and description.
type SkillEntry struct {
	Name        string
	Description string
}

// SkillLoadResult summarizes loaded skill names and any diagnostics from AddSearchPath.
type SkillLoadResult struct {
	Loaded      []string
	Diagnostics [][2]string
}

// SkillActivation records the activated skill content and updated active/evicted LRU lists.
type SkillActivation struct {
	Name         string
	Description  string
	Content      string
	ActiveSkills []string
	Evicted      []string
}

// SkillActivationTransition records an LRU skill activation transition.
type SkillActivationTransition struct {
	ActiveSkills []string
	Evicted      []string
}

// SkillCatalog manages Rust-owned skill registration, search, LRU activation, and tool binding.
type SkillCatalog struct {
	client *IshClient
	handle string
	closed bool
}

func NewSkillCatalog(client *IshClient) (*SkillCatalog, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	res, err := client.Invoke("skills.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	return &SkillCatalog{client: client, handle: res["handle"].(string)}, nil
}

func (c *SkillCatalog) Handle() (string, error) {
	return c.handle, nil
}

func (c *SkillCatalog) Register(name string, description string, content string) error {
	_, err := c.client.Invoke("skills.register", map[string]any{
		"handle": c.handle, "name": name, "description": description, "content": content,
	})
	return err
}

func (c *SkillCatalog) AddSearchPath(path string) (SkillLoadResult, error) {
	res, err := c.client.Invoke("skills.add_search_path", map[string]any{"handle": c.handle, "path": path})
	if err != nil {
		return SkillLoadResult{}, err
	}
	var diags [][2]string
	if rawDiags, ok := res["diagnostics"].([]any); ok {
		for _, item := range rawDiags {
			if pair, ok := item.([]any); ok && len(pair) >= 2 {
				diags = append(diags, [2]string{asString(pair[0]), asString(pair[1])})
			}
		}
	}
	return SkillLoadResult{Loaded: toStringSlice(res["loaded"]), Diagnostics: diags}, nil
}

func (c *SkillCatalog) Remove(name string) (bool, error) {
	res, err := c.client.Invoke("skills.remove", map[string]any{"handle": c.handle, "name": name})
	if err != nil {
		return false, err
	}
	removed, _ := res["removed"].(bool)
	return removed, nil
}

func (c *SkillCatalog) Get(name string) (*string, error) {
	res, err := c.client.Invoke("skills.get", map[string]any{"handle": c.handle, "name": name})
	if err != nil {
		return nil, err
	}
	s, ok := res["content"].(string)
	if !ok || res["content"] == nil {
		return nil, nil
	}
	return &s, nil
}

func (c *SkillCatalog) List() ([]SkillEntry, error) {
	res, err := c.client.Invoke("skills.list", map[string]any{"handle": c.handle})
	if err != nil {
		return nil, err
	}
	raw, _ := res["skills"].([]any)
	entries := make([]SkillEntry, 0, len(raw))
	for _, item := range raw {
		if pair, ok := item.([]any); ok && len(pair) >= 2 {
			entries = append(entries, SkillEntry{Name: asString(pair[0]), Description: asString(pair[1])})
		}
	}
	return entries, nil
}

func (c *SkillCatalog) Search(query string, limit int) ([]string, error) {
	res, err := c.client.Invoke("skills.search", map[string]any{"handle": c.handle, "query": query, "limit": limit})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["skills"]), nil
}

func (c *SkillCatalog) GetCatalogPrompt(maxItems *int, catalogFormat string) (string, error) {
	payload := map[string]any{"handle": c.handle}
	if maxItems != nil {
		payload["max_items"] = *maxItems
	}
	if catalogFormat != "" {
		payload["catalog_format"] = catalogFormat
	}
	res, err := c.client.Invoke("skills.prompt", payload)
	if err != nil {
		return "", err
	}
	return asString(res["prompt"]), nil
}

func (c *SkillCatalog) AgentTools(maxActive *int) ([]AgentTool, error) {
	payload := map[string]any{"handle": c.handle}
	if maxActive != nil {
		payload["max_active"] = *maxActive
	}
	res, err := c.client.Invoke("skills.agent_tools", payload)
	if err != nil {
		return nil, err
	}
	return decodeAgentTools(res["tools"])
}

func (c *SkillCatalog) Activate(name string, activeSkills []string, maxActive *int) (SkillActivation, error) {
	p := map[string]any{"handle": c.handle, "name": name, "active_skills": activeSkills, "max_active": nil}
	if maxActive != nil {
		p["max_active"] = *maxActive
	}
	r, e := c.client.Invoke("skills.activate_stateless", p)
	if e != nil {
		return SkillActivation{}, e
	}
	return SkillActivation{Name: asString(r["name"]), Description: asString(r["description"]), Content: asString(r["content"]), ActiveSkills: toStringSlice(r["active_skills"]), Evicted: toStringSlice(r["evicted"])}, nil
}
func (c *SkillCatalog) FormatActivation(name, content string, options map[string]any) (map[string]any, error) {
	p := map[string]any{"name": name, "content": content}
	for k, v := range options {
		p[k] = v
	}
	return c.client.Invoke("skills.activation.format", p)
}

func (c *SkillCatalog) ActivateCurrent(name string, maxActive *int) (SkillActivation, error) {
	payload := map[string]any{"handle": c.handle, "name": name}
	if maxActive != nil {
		payload["max_active"] = *maxActive
	}
	res, err := c.client.Invoke("skills.activate", payload)
	if err != nil {
		return SkillActivation{}, err
	}
	return SkillActivation{
		Name:         asString(res["name"]),
		Description:  asString(res["description"]),
		Content:      asString(res["content"]),
		ActiveSkills: toStringSlice(res["active_skills"]),
		Evicted:      toStringSlice(res["evicted"]),
	}, nil
}

func (c *SkillCatalog) ActiveSkills() ([]string, error) {
	res, err := c.client.Invoke("skills.active", map[string]any{"handle": c.handle})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["active_skills"]), nil
}

func (c *SkillCatalog) DeactivateCurrent(name string) ([]string, error) {
	res, err := c.client.Invoke("skills.deactivate", map[string]any{"handle": c.handle, "name": name})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["active_skills"]), nil
}

func (c *SkillCatalog) ActivationTransition(activeSkills []string, skillName string, maxActive *int, action string) (SkillActivationTransition, error) {
	payload := map[string]any{"active_skills": activeSkills, "skill_name": skillName}
	if action != "" {
		payload["action"] = action
	}
	if maxActive != nil {
		payload["max_active"] = *maxActive
	}
	res, err := c.client.Invoke("skills.activation.transition", payload)
	if err != nil {
		return SkillActivationTransition{}, err
	}
	return SkillActivationTransition{
		ActiveSkills: toStringSlice(res["active_skills"]),
		Evicted:      toStringSlice(res["evicted"]),
	}, nil
}

func (c *SkillCatalog) ListFiles(skillDir string, subdir string) ([]string, error) {
	args := map[string]any{"skill_dir": skillDir}
	if subdir != "" {
		args["subdir"] = subdir
	}
	res, err := c.client.Invoke("skills.list_files", args)
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["files"]), nil
}

func (c *SkillCatalog) ReadReference(skillDir string, skillName string, relativePath string) (string, error) {
	res, err := c.client.Invoke("skills.read_reference", map[string]any{
		"skill_dir": skillDir, "skill_name": skillName, "relative_path": relativePath,
	})
	if err != nil {
		return "", err
	}
	return asString(res["content"]), nil
}

func (c *SkillCatalog) ParseMarkdown(content string) (map[string]any, string, error) {
	res, err := c.client.Invoke("skills.parse_markdown", map[string]any{"content": content})
	if err != nil {
		return nil, "", err
	}
	fm, _ := res["frontmatter"].(map[string]any)
	return fm, asString(res["body"]), nil
}

func (c *SkillCatalog) Close() error {
	if c.closed {
		return nil
	}
	c.closed = true
	_, err := c.client.Invoke("handle.close", map[string]any{"handle": c.handle})
	return err
}

// ObjectTable wraps Rust's content-addressed byte/text object table.
type ObjectTable struct {
	client *IshClient
	handle string
	closed bool
}

func NewObjectTable(client *IshClient) (*ObjectTable, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	res, err := client.Invoke("data.object.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	return &ObjectTable{client: client, handle: res["handle"].(string)}, nil
}

func (o *ObjectTable) Handle() (string, error) {
	return o.handle, nil
}

func (o *ObjectTable) Count() (int, error) {
	res, err := o.client.Invoke("data.object.len", map[string]any{"handle": o.handle})
	if err != nil {
		return 0, err
	}
	return int(toInt64(res["count"])), nil
}

func (o *ObjectTable) StoreText(text string) (string, error) {
	res, err := o.client.Invoke("data.object.store", map[string]any{"handle": o.handle, "text": text})
	if err != nil {
		return "", err
	}
	return asString(res["reference"]), nil
}

func (o *ObjectTable) StoreBytes(raw []byte) (string, error) {
	ints := make([]int, len(raw))
	for i, b := range raw {
		ints[i] = int(b)
	}
	res, err := o.client.Invoke("data.object.store", map[string]any{"handle": o.handle, "bytes": ints})
	if err != nil {
		return "", err
	}
	return asString(res["reference"]), nil
}

func (o *ObjectTable) Get(ref string) ([]byte, bool, error) {
	res, err := o.client.Invoke("data.object.get", map[string]any{"handle": o.handle, "reference": ref})
	if err != nil {
		return nil, false, err
	}
	if res["bytes"] == nil {
		return nil, false, nil
	}
	return toByteSlice(res["bytes"]), true, nil
}

func (o *ObjectTable) GetString(ref string) (*string, error) {
	res, err := o.client.Invoke("data.object.get_str", map[string]any{"handle": o.handle, "reference": ref})
	if err != nil {
		return nil, err
	}
	s, ok := res["text"].(string)
	if !ok || res["text"] == nil {
		return nil, nil
	}
	return &s, nil
}

func (o *ObjectTable) Contains(ref string) (bool, error) {
	res, err := o.client.Invoke("data.object.contains", map[string]any{"handle": o.handle, "reference": ref})
	if err != nil {
		return false, err
	}
	c, _ := res["contains"].(bool)
	return c, nil
}

func (o *ObjectTable) Clear() error {
	_, err := o.client.Invoke("data.object.clear", map[string]any{"handle": o.handle})
	return err
}

func (o *ObjectTable) Delete(ref string) (bool, error) {
	res, err := o.client.Invoke("data.object.delete", map[string]any{"handle": o.handle, "reference": ref})
	if err != nil {
		return false, err
	}
	d, _ := res["deleted"].(bool)
	return d, nil
}

func (o *ObjectTable) Close() error {
	if o.closed {
		return nil
	}
	o.closed = true
	_, err := o.client.Invoke("handle.close", map[string]any{"handle": o.handle})
	return err
}

// BlobData holds a blob reference and metadata returned by BlobTable.Store.
type BlobData struct {
	Reference string
	Metadata  map[string]any
}

// BlobCacheStats reports current cached bytes and capacity on a BlobTable.
type BlobCacheStats struct {
	CachedBytes        int64
	CacheCapacityBytes int64
}

// BlobTable wraps Rust's content-addressed binary/text blob table with LRU cache.
type BlobTable struct {
	client *IshClient
	handle string
	closed bool
}

func NewBlobTable(client *IshClient, directory string, cacheCapacityBytes *int64) (*BlobTable, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	payload := map[string]any{}
	if directory != "" {
		payload["directory"] = directory
	}
	if cacheCapacityBytes != nil {
		payload["cache_capacity_bytes"] = *cacheCapacityBytes
	}
	res, err := client.Invoke("data.blob.create", payload)
	if err != nil {
		return nil, err
	}
	return &BlobTable{client: client, handle: res["handle"].(string)}, nil
}

func (b *BlobTable) Handle() (string, error) {
	return b.handle, nil
}

func (b *BlobTable) StoreText(text string, mimeType string, filename string) (BlobData, error) {
	payload := map[string]any{"handle": b.handle, "text": text}
	if mimeType != "" {
		payload["mime_type"] = mimeType
	}
	if filename != "" {
		payload["filename"] = filename
	}
	res, err := b.client.Invoke("data.blob.store", payload)
	if err != nil {
		return BlobData{}, err
	}
	meta, _ := res["metadata"].(map[string]any)
	return BlobData{Reference: asString(res["reference"]), Metadata: meta}, nil
}

func (b *BlobTable) StoreBytes(raw []byte, mimeType string, filename string) (BlobData, error) {
	ints := make([]int, len(raw))
	for i, v := range raw {
		ints[i] = int(v)
	}
	payload := map[string]any{"handle": b.handle, "bytes": ints, "mime_type": mimeType}
	if filename != "" {
		payload["filename"] = filename
	}
	res, err := b.client.Invoke("data.blob.store", payload)
	if err != nil {
		return BlobData{}, err
	}
	meta, _ := res["metadata"].(map[string]any)
	return BlobData{Reference: asString(res["reference"]), Metadata: meta}, nil
}

func (b *BlobTable) Get(ref string) ([]byte, error) {
	res, err := b.client.Invoke("data.blob.get", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return nil, err
	}
	return toByteSlice(res["bytes"]), nil
}

func (b *BlobTable) Metadata(ref string) (map[string]any, error) {
	res, err := b.client.Invoke("data.blob.metadata", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return nil, err
	}
	meta, _ := res["metadata"].(map[string]any)
	return meta, nil
}

func (b *BlobTable) Contains(ref string) (bool, error) {
	res, err := b.client.Invoke("data.blob.contains", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return false, err
	}
	c, _ := res["contains"].(bool)
	return c, nil
}

func (b *BlobTable) GetPath(ref string) (string, error) {
	res, err := b.client.Invoke("data.blob.path", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return "", err
	}
	return asString(res["path"]), nil
}

func (b *BlobTable) Resolve(ref string) ([]byte, error) { return b.Get(ref) }

func (b *BlobTable) CacheStats() (BlobCacheStats, error) {
	res, err := b.client.Invoke("data.blob.cache_stats", map[string]any{"handle": b.handle})
	if err != nil {
		return BlobCacheStats{}, err
	}
	return BlobCacheStats{
		CachedBytes:        toInt64(res["cached_bytes"]),
		CacheCapacityBytes: toInt64(res["cache_capacity_bytes"]),
	}, nil
}

func (b *BlobTable) Clear() error {
	_, err := b.client.Invoke("data.blob.clear", map[string]any{"handle": b.handle})
	return err
}

func (b *BlobTable) Delete(ref string) (bool, error) {
	res, err := b.client.Invoke("data.blob.delete", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return false, err
	}
	d, _ := res["deleted"].(bool)
	return d, nil
}

func (b *BlobTable) Close() error {
	if b.closed {
		return nil
	}
	b.closed = true
	_, err := b.client.Invoke("handle.close", map[string]any{"handle": b.handle})
	return err
}

func decodeAgentTools(raw any) ([]AgentTool, error) {
	encoded, err := encodeJSONValue(raw)
	if err != nil {
		return nil, err
	}
	var tools []AgentTool
	if err := json.Unmarshal([]byte(encoded), &tools); err != nil {
		return nil, err
	}
	return tools, nil
}

func toStringSlice(v any) []string {
	arr, _ := v.([]any)
	out := make([]string, 0, len(arr))
	for _, item := range arr {
		out = append(out, asString(item))
	}
	return out
}

func toMapSlice(v any) []map[string]any {
	arr, _ := v.([]any)
	out := make([]map[string]any, 0, len(arr))
	for _, item := range arr {
		if m, ok := item.(map[string]any); ok {
			out = append(out, m)
		}
	}
	return out
}

func toByteSlice(v any) []byte {
	arr, _ := v.([]any)
	out := make([]byte, len(arr))
	for i, item := range arr {
		out[i] = byte(toInt64(item))
	}
	return out
}

func toInt64(v any) int64 {
	switch n := v.(type) {
	case json.Number:
		if i, err := n.Int64(); err == nil {
			return i
		}
		if f, err := n.Float64(); err == nil {
			return int64(f)
		}
	case float64:
		return int64(n)
	case int64:
		return n
	case int:
		return int64(n)
	}
	return 0
}

func toUint64(v any) uint64 {
	switch n := v.(type) {
	case json.Number:
		if i, err := n.Int64(); err == nil && i >= 0 {
			return uint64(i)
		}
	case float64:
		return uint64(n)
	case int64:
		return uint64(n)
	case uint64:
		return n
	}
	return 0
}

func toFloat64(v any) float64 {
	switch n := v.(type) {
	case json.Number:
		if f, err := n.Float64(); err == nil {
			return f
		}
	case float64:
		return n
	case int64:
		return float64(n)
	case int:
		return float64(n)
	}
	return 0
}

func asString(v any) string {
	s, _ := v.(string)
	return s
}
