package ish

import (
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"strings"
	"sync"
	"time"
)

type hostContextEntry struct {
	value       any
	author      string
	description string
	timestamp   float64
}

// ContextStore wraps Rust-owned pass-by-reference context storage and document retrieval.
type ContextStore struct {
	client     *IshClient
	handle     string
	storageDir string
	mu         sync.RWMutex
	hostValues map[string]hostContextEntry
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
		hostValues: make(map[string]hostContextEntry),
	}, nil
}

// Handle returns the underlying Rust context handle identifier.
func (s *ContextStore) Handle() (string, error) {
	if err := s.ensureOpen(); err != nil {
		return "", err
	}
	return s.handle, nil
}

// Set stores a value in the context store with default author/description.
func (s *ContextStore) Set(key string, value any) (uint64, error) {
	return s.SetWithRevision(key, value, nil, "", "", nil)
}

// SetWithRevision stores a JSON-portable value in Rust or retains a non-JSON host value locally.
func (s *ContextStore) SetWithRevision(key string, value any, expectedRev *uint64, author string, description string, timestamp *float64) (uint64, error) {
	if err := s.ensureOpen(); err != nil {
		return 0, err
	}
	if _, err := encodeJSONValue(value); err != nil {
		return s.SetHostValue(key, value, author, description)
	}
	s.mu.Lock()
	delete(s.hostValues, key)
	s.mu.Unlock()
	payload := map[string]any{
		"handle":      s.handle,
		"key":         key,
		"value":       value,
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

// SetHostValue retains a Go-only value in memory while removing any same-key Rust entry.
func (s *ContextStore) SetHostValue(key string, value any, author string, description string) (uint64, error) {
	if err := s.ensureOpen(); err != nil {
		return 0, err
	}
	if author == "" {
		author = "system"
	}
	if _, err := s.client.Invoke("context.delete", map[string]any{"handle": s.handle, "key": key}); err != nil {
		return 0, err
	}
	s.mu.Lock()
	s.hostValues[key] = hostContextEntry{
		value:       value,
		author:      author,
		description: description,
		timestamp:   float64(time.Now().UnixMilli()) / 1000.0,
	}
	s.mu.Unlock()
	return 1, nil
}

// GetHostValue retrieves either a host-retained value or a portable Rust context value.
func (s *ContextStore) GetHostValue(key string) (any, bool, error) {
	if err := s.ensureOpen(); err != nil {
		return nil, false, err
	}
	if v, ok := s.tryGetHostValue(key); ok {
		return v, true, nil
	}
	entry, ok, err := s.Get(key)
	if err != nil || !ok {
		return nil, false, err
	}
	return entry["value"], true, nil
}

func (s *ContextStore) tryGetHostValue(key string) (any, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	entry, ok := s.hostValues[key]
	if !ok {
		return nil, false
	}
	return entry.value, true
}

// Get fetches a context entry record from Rust (returns found=false if missing).
func (s *ContextStore) Get(key string) (map[string]any, bool, error) {
	if err := s.ensureOpen(); err != nil {
		return nil, false, err
	}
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

// Has checks whether a key exists in Rust context or local host values.
func (s *ContextStore) Has(key string) (bool, error) {
	if err := s.ensureOpen(); err != nil {
		return false, err
	}
	s.mu.RLock()
	_, local := s.hostValues[key]
	s.mu.RUnlock()
	if local {
		return true, nil
	}
	res, err := s.client.Invoke("context.has", map[string]any{"handle": s.handle, "key": key})
	if err != nil {
		return false, err
	}
	exists, _ := res["exists"].(bool)
	return exists, nil
}

// Delete removes a key from local host entries or Rust context.
func (s *ContextStore) Delete(key string, expectedRev ...uint64) (bool, error) {
	if err := s.ensureOpen(); err != nil {
		return false, err
	}
	s.mu.Lock()
	if _, ok := s.hostValues[key]; ok {
		delete(s.hostValues, key)
		s.mu.Unlock()
		return true, nil
	}
	s.mu.Unlock()
	payload := map[string]any{"handle": s.handle, "key": key}
	if len(expectedRev) > 0 {
		payload["expected_rev"] = expectedRev[0]
	}
	res, err := s.client.Invoke("context.delete", payload)
	if err != nil {
		return false, err
	}
	deleted, _ := res["deleted"].(bool)
	return deleted, nil
}

// List returns metadata for all entries stored in Rust and locally.
func (s *ContextStore) List() ([]map[string]any, error) {
	if err := s.ensureOpen(); err != nil {
		return nil, err
	}
	res, err := s.client.Invoke("context.list", map[string]any{"handle": s.handle})
	if err != nil {
		return nil, err
	}
	out := toMapSlice(res["entries"])
	s.mu.RLock()
	hostCopy := maps.Clone(s.hostValues)
	s.mu.RUnlock()
	formatted, err := s.client.Invoke("context.format_host_entries", map[string]any{"prompt": "", "entries": hostContextPreviewInputs(hostCopy)})
	if err != nil {
		return nil, err
	}
	previews := map[string]string{}
	for _, entry := range toMapSlice(formatted["entries"]) {
		previews[asString(entry["key"])] = asString(entry["preview"])
	}
	for k, v := range hostCopy {
		out = append(out, map[string]any{
			"key":         k,
			"author":      v.author,
			"description": v.description,
			"preview":     previews[k],
			"timestamp":   v.timestamp,
			"revision":    1,
		})
	}
	return out, nil
}

// Prompt renders the Rust context summary block plus any host-local entries.
func (s *ContextStore) Prompt() (string, error) {
	if err := s.ensureOpen(); err != nil {
		return "", err
	}
	res, err := s.client.Invoke("context.prompt", map[string]any{"handle": s.handle})
	if err != nil {
		return "", err
	}
	prompt, _ := res["prompt"].(string)
	s.mu.RLock()
	hostCopy := maps.Clone(s.hostValues)
	s.mu.RUnlock()
	if len(hostCopy) == 0 {
		return prompt, nil
	}
	formatted, err := s.client.Invoke("context.format_host_entries", map[string]any{"prompt": prompt, "entries": hostContextPreviewInputs(hostCopy)})
	if err != nil {
		return "", err
	}
	return asString(formatted["prompt"]), nil
}

func hostContextPreviewInputs(entries map[string]hostContextEntry) []map[string]any {
	values := make([]map[string]any, 0, len(entries))
	for key, entry := range entries {
		text := fmt.Sprint(entry.value)
		if entry.value == nil {
			text = "null"
		}
		values = append(values, map[string]any{"key": key, "text": text})
	}
	return values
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
	if err := s.ensureOpen(); err != nil {
		return nil, err
	}
	return s.client.Invoke("context.document.stats", map[string]any{"handle": s.handle, "key": key})
}

// ReadLines returns a bounded 1-indexed line slice from context.
func (s *ContextStore) ReadLines(key string, startLine *int, endLine *int) (any, error) {
	if err := s.ensureOpen(); err != nil {
		return nil, err
	}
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
	if err := s.ensureOpen(); err != nil {
		return nil, err
	}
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
	if err := s.ensureOpen(); err != nil {
		return nil, err
	}
	res, err := s.client.Invoke("context.grep", map[string]any{
		"handle": s.handle, "key": key, "pattern": pattern, "context_lines": contextLines, "max_matches": maxMatches,
	})
	if err != nil {
		return nil, err
	}
	items, _ := res["matches"].([]any)
	if items == nil {
		return []any{}, nil
	}
	return items, nil
}

// Append appends text content to an existing entry with optional optimistic locking.
func (s *ContextStore) Append(key string, content string, author string, expectedRev *uint64) (uint64, error) {
	if err := s.ensureOpen(); err != nil {
		return 0, err
	}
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
	if err := s.ensureOpen(); err != nil {
		return 0, err
	}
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
	if err := s.ensureOpen(); err != nil {
		return 0, err
	}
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
	if err := s.ensureOpen(); err != nil {
		return "", err
	}
	if s.storageDir == "" {
		return "", errors.New("ContextStore has no storage directory configured")
	}
	res, err := s.client.Invoke("context.check_storage_path", map[string]any{"storage_dir": s.storageDir, "filename": filename})
	if err != nil {
		return "", err
	}
	p, _ := res["path"].(string)
	return p, nil
}

// WriteFile writes an artifact file under storage_dir.
func (s *ContextStore) WriteFile(filename string, content string) (string, error) {
	if err := s.ensureOpen(); err != nil {
		return "", err
	}
	if s.storageDir == "" {
		return "", errors.New("ContextStore has no storage directory configured")
	}
	res, err := s.client.Invoke("context.file.write", map[string]any{"storage_dir": s.storageDir, "filename": filename, "content": content})
	if err != nil {
		return "", err
	}
	p, _ := res["path"].(string)
	return p, nil
}

// ReadFile reads an artifact file under storage_dir.
func (s *ContextStore) ReadFile(filename string) (string, error) {
	if err := s.ensureOpen(); err != nil {
		return "", err
	}
	if s.storageDir == "" {
		return "", errors.New("ContextStore has no storage directory configured")
	}
	res, err := s.client.Invoke("context.file.read", map[string]any{"storage_dir": s.storageDir, "filename": filename})
	if err != nil {
		return "", err
	}
	out, _ := res["content"].(string)
	return out, nil
}

// ListFiles lists artifact files under storage_dir.
func (s *ContextStore) ListFiles() ([]string, error) {
	if err := s.ensureOpen(); err != nil {
		return nil, err
	}
	if s.storageDir == "" {
		return nil, errors.New("ContextStore has no storage directory configured")
	}
	res, err := s.client.Invoke("skills.list_files", map[string]any{"skill_dir": s.storageDir, "subdir": "."})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["files"]), nil
}

// AgentTools returns Rust-generated context/blackboard tools for an agent run.
func (s *ContextStore) AgentTools(agentName string, defaultKey string) ([]AgentTool, error) {
	return s.agentTools(agentName, defaultKey, false)
}

func (s *ContextStore) agentTools(agentName string, defaultKey string, blackboardOnly bool) ([]AgentTool, error) {
	if err := s.ensureOpen(); err != nil {
		return nil, err
	}
	payload := map[string]any{"handle": s.handle}
	if agentName != "" {
		payload["agent_name"] = agentName
	}
	if defaultKey != "" {
		payload["default_key"] = defaultKey
	}
	if s.storageDir != "" {
		payload["storage_dir"] = s.storageDir
	}
	if blackboardOnly {
		payload["blackboard_only"] = true
	}
	res, err := s.client.Invoke("context.agent_tools", payload)
	if err != nil {
		return nil, err
	}
	return decodeAgentTools(res["tools"])
}

// Clear empties all context entries.
func (s *ContextStore) Clear() error {
	if err := s.ensureOpen(); err != nil {
		return err
	}
	s.mu.Lock()
	s.hostValues = make(map[string]hostContextEntry)
	s.mu.Unlock()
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
	s.hostValues = nil
	s.mu.Unlock()
	_, err := s.client.Invoke("handle.close", map[string]any{"handle": s.handle})
	return err
}

func (s *ContextStore) ensureOpen() error {
	s.mu.RLock()
	closed := s.closed
	s.mu.RUnlock()
	if closed {
		return errors.New("ContextStore is closed")
	}
	return nil
}

func (s *ContextStore) documentCall(operation string, payload map[string]any) (string, error) {
	if err := s.ensureOpen(); err != nil {
		return "", err
	}
	payload["handle"] = s.handle
	res, err := s.client.Invoke(operation, payload)
	if err != nil {
		return "", err
	}
	out, _ := res["output"].(string)
	return out, nil
}

// ProgressiveContext exposes only the Rust progressive Blackboard tool.
type ProgressiveContext struct {
	context    *ContextStore
	defaultKey string
}

// NewProgressiveContext binds a ContextStore and optional Rust-owned defaultKey.
func NewProgressiveContext(ctx *ContextStore, defaultKey string) (*ProgressiveContext, error) {
	if ctx == nil {
		return nil, errors.New("context must not be nil")
	}
	return &ProgressiveContext{context: ctx, defaultKey: defaultKey}, nil
}

// GetTools returns the single Blackboard AgentTool for an agent run.
func (p *ProgressiveContext) GetTools(agentName string) ([]AgentTool, error) {
	return p.context.agentTools(agentName, p.defaultKey, true)
}

// DocumentIndex provides standalone Rust progressive indexing for a single document.
type DocumentIndex struct {
	context *ContextStore
	Key     string
}

// NewDocumentIndex creates a DocumentIndex populated with source.
func NewDocumentIndex(client *IshClient, source string) (*DocumentIndex, error) {
	ctx, err := NewContextStore(client, "")
	if err != nil {
		return nil, err
	}
	if _, err := ctx.Set("document", source); err != nil {
		ctx.Close()
		return nil, err
	}
	return &DocumentIndex{context: ctx, Key: "document"}, nil
}

func (d *DocumentIndex) Inspect() (string, error) { return d.context.InspectDocument(d.Key) }
func (d *DocumentIndex) Search(query string, limit int) (string, error) {
	return d.context.SearchDocument(d.Key, query, limit)
}
func (d *DocumentIndex) Compare(queries []DocumentQuery, limitEach int) (string, error) {
	return d.context.CompareDocument(d.Key, queries, limitEach)
}
func (d *DocumentIndex) Read(startLine int, endLine *int, path string, full bool) (string, error) {
	return d.context.ReadDocument(d.Key, startLine, endLine, path, full)
}
func (d *DocumentIndex) Stats() (map[string]any, error) { return d.context.DocumentStats(d.Key) }
func (d *DocumentIndex) Close() error                   { return d.context.Close() }

// ContextOffloader wraps Rust's context.offload_output routine.
type ContextOffloader struct{}

// Offload delegates artifact offloading for oversized tool output to Rust.
func (ContextOffloader) Offload(client *IshClient, output string, maxBytes int, directory string, entityName string, spanID string, previewChars int) (*string, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	if directory == "" {
		directory = ".offload"
	}
	if entityName == "" {
		entityName = "tool"
	}
	if spanID == "" {
		spanID = "span"
	}
	res, err := client.Invoke("context.offload_output", map[string]any{
		"output":        output,
		"max_bytes":     maxBytes,
		"directory":     directory,
		"entity_name":   entityName,
		"span_id":       spanID,
		"preview_chars": previewChars,
	})
	if err != nil {
		return nil, err
	}
	s, ok := res["offloaded"].(string)
	if !ok || res["offloaded"] == nil {
		return nil, nil
	}
	return &s, nil
}

// ContextCompactor compacts message histories using Rust's context.compact_messages.
type ContextCompactor struct{}

// Compact compresses conversation messages via context.compact_messages.
func (ContextCompactor) Compact(client *IshClient, messages []map[string]any, maxMessages int, keepFirst int, keepLast int) ([]any, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	data, err := client.InvokeRaw("context.compact_messages", map[string]any{
		"messages":     messages,
		"max_messages": maxMessages,
		"keep_first":   keepFirst,
		"keep_last":    keepLast,
	})
	if err != nil {
		return nil, err
	}
	arr, _ := data.([]any)
	if arr == nil {
		return []any{}, nil
	}
	return arr, nil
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
	if idx.closed {
		return 0, errors.New("BM25Index is closed")
	}
	res, err := idx.client.Invoke("bm25.num_docs", map[string]any{"handle": idx.handle})
	if err != nil {
		return 0, err
	}
	return int(toInt64(res["num_docs"])), nil
}

func (idx *BM25Index) Tokenize(text string) ([]string, error) {
	if idx.closed {
		return nil, errors.New("BM25Index is closed")
	}
	res, err := idx.client.Invoke("bm25.tokenize", map[string]any{"text": text})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["tokens"]), nil
}

func (idx *BM25Index) AddDocument(text string, metadata any) (int, error) {
	if idx.closed {
		return 0, errors.New("BM25Index is closed")
	}
	res, err := idx.client.Invoke("bm25.add", map[string]any{"handle": idx.handle, "text": text, "metadata": metadata})
	if err != nil {
		return 0, err
	}
	id := int(toInt64(res["doc_id"]))
	return id, nil
}

func (idx *BM25Index) Search(query string, topK int) ([]Bm25Hit, error) {
	if idx.closed {
		return nil, errors.New("BM25Index is closed")
	}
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
	if nodeID == "" {
		nodeID = "default"
	}
	res, err := client.Invoke("scratchpad.create", map[string]any{"node_id": nodeID})
	if err != nil {
		return nil, err
	}
	return &LwwScratchpad{client: client, handle: res["handle"].(string)}, nil
}

func (p *LwwScratchpad) Set(key string, value any, timestamp *float64) error {
	if p.closed {
		return errors.New("LwwScratchpad is closed")
	}
	payload := map[string]any{"handle": p.handle, "key": key, "value": value}
	if timestamp != nil {
		payload["timestamp"] = *timestamp
	}
	_, err := p.client.Invoke("scratchpad.set", payload)
	return err
}

func (p *LwwScratchpad) Get(key string) (any, error) {
	if p.closed {
		return nil, errors.New("LwwScratchpad is closed")
	}
	res, err := p.client.Invoke("scratchpad.get", map[string]any{"handle": p.handle, "key": key})
	if err != nil {
		return nil, err
	}
	return res["value"], nil
}

func (p *LwwScratchpad) Export() (map[string]any, error) {
	if p.closed {
		return nil, errors.New("LwwScratchpad is closed")
	}
	return p.client.Invoke("scratchpad.export", map[string]any{"handle": p.handle})
}

func (p *LwwScratchpad) Merge(entries map[string]any) (int, error) {
	if p.closed {
		return 0, errors.New("LwwScratchpad is closed")
	}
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
	payload := map[string]any{}
	if defaultScope != "" {
		payload["default_scope"] = defaultScope
	}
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
	if persistence.closed {
		return nil, errors.New("PersistenceStore is closed")
	}
	if persistence.client != client {
		return nil, errors.New("PersistenceStore belongs to a different IshClient")
	}
	payload["persistence_handle"] = persistence.Handle
	return payload, nil
}

func (m *MemoryStore) Store(key string, content string, scope string) error {
	if m.closed {
		return errors.New("MemoryStore is closed")
	}
	payload := map[string]any{"handle": m.handle, "key": key, "content": content}
	if scope != "" {
		payload["scope"] = scope
	}
	_, err := m.client.Invoke("memory.store", payload)
	return err
}

func (m *MemoryStore) Get(key string, scope string) (*string, error) {
	if m.closed {
		return nil, errors.New("MemoryStore is closed")
	}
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
	if m.closed {
		return MemorySearchResult{}, errors.New("MemoryStore is closed")
	}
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
	if m.closed {
		return "", errors.New("MemoryStore is closed")
	}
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
	if m.closed {
		return "", errors.New("MemoryStore is closed")
	}
	res, err := m.client.Invoke("memory.prompt", map[string]any{"handle": m.handle})
	if err != nil {
		return "", err
	}
	return asString(res["prompt_block"]), nil
}

func (m *MemoryStore) AgentTools() ([]AgentTool, error) {
	if m.closed {
		return nil, errors.New("MemoryStore is closed")
	}
	res, err := m.client.Invoke("memory.agent_tools", map[string]any{"handle": m.handle})
	if err != nil {
		return nil, err
	}
	return decodeAgentTools(res["tools"])
}

func (m *MemoryStore) Clear() error {
	if m.closed {
		return errors.New("MemoryStore is closed")
	}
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
	if a.closed {
		return "", errors.New("AgentsMdMemory is closed")
	}
	res, err := a.client.Invoke("agents_md.load", map[string]any{"handle": a.handle})
	if err != nil {
		return "", err
	}
	return asString(res["content"]), nil
}

func (a *AgentsMdMemory) Append(content string) error {
	if a.closed {
		return errors.New("AgentsMdMemory is closed")
	}
	_, err := a.client.Invoke("agents_md.append", map[string]any{"handle": a.handle, "content": content})
	return err
}

func (a *AgentsMdMemory) AppendPitfall(pitfall string, context string) error {
	if a.closed {
		return errors.New("AgentsMdMemory is closed")
	}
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
	if c.closed {
		return "", errors.New("SkillCatalog is closed")
	}
	return c.handle, nil
}

func (c *SkillCatalog) Register(name string, description string, content string) error {
	if c.closed {
		return errors.New("SkillCatalog is closed")
	}
	_, err := c.client.Invoke("skills.register", map[string]any{
		"handle": c.handle, "name": name, "description": description, "content": content,
	})
	return err
}

func (c *SkillCatalog) AddSearchPath(path string) (SkillLoadResult, error) {
	if c.closed {
		return SkillLoadResult{}, errors.New("SkillCatalog is closed")
	}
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
	if c.closed {
		return false, errors.New("SkillCatalog is closed")
	}
	res, err := c.client.Invoke("skills.remove", map[string]any{"handle": c.handle, "name": name})
	if err != nil {
		return false, err
	}
	removed, _ := res["removed"].(bool)
	return removed, nil
}

func (c *SkillCatalog) Get(name string) (*string, error) {
	if c.closed {
		return nil, errors.New("SkillCatalog is closed")
	}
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
	if c.closed {
		return nil, errors.New("SkillCatalog is closed")
	}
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
	if c.closed {
		return nil, errors.New("SkillCatalog is closed")
	}
	res, err := c.client.Invoke("skills.search", map[string]any{"handle": c.handle, "query": query, "limit": limit})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["skills"]), nil
}

func (c *SkillCatalog) GetCatalogPrompt(maxItems *int, catalogFormat string) (string, error) {
	if c.closed {
		return "", errors.New("SkillCatalog is closed")
	}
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
	if c.closed {
		return nil, errors.New("SkillCatalog is closed")
	}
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

func (c *SkillCatalog) AttachToAgent(request AgentRunRequest, maxActive *int) (AgentRunRequest, error) {
	if c.closed {
		return AgentRunRequest{}, errors.New("SkillCatalog is closed")
	}
	prompt, err := c.GetCatalogPrompt(nil, "")
	if err != nil {
		return AgentRunRequest{}, err
	}
	sys := ""
	if request.SystemPrompt != nil {
		sys = *request.SystemPrompt
	}
	merged, err := c.client.Invoke("skills.attach_prompt", map[string]any{"prompt": sys, "catalog_prompt": prompt})
	if err != nil {
		return AgentRunRequest{}, err
	}
	sys = asString(merged["prompt"])
	tools, err := c.AgentTools(maxActive)
	if err != nil {
		return AgentRunRequest{}, err
	}
	out := request
	out.SkillCatalogHandle = c.handle
	out.SystemPrompt = &sys
	out.Tools = append(append([]AgentTool(nil), request.Tools...), tools...)
	return out, nil
}

func (c *SkillCatalog) BindTool(tool AgentTool, skillName string) (AgentTool, error) {
	if c.closed {
		return AgentTool{}, errors.New("SkillCatalog is closed")
	}
	if strings.TrimSpace(skillName) == "" {
		return AgentTool{}, errors.New("skillName must not be blank")
	}
	content, err := c.Get(skillName)
	if err != nil {
		return AgentTool{}, err
	}
	if content == nil {
		return AgentTool{}, fmt.Errorf("skill '%s' not found", skillName)
	}
	out := tool
	out.RequiresSkill = skillName
	out.SkillCatalogHandle = c.handle
	return out, nil
}

func (c *SkillCatalog) Activate(name string, activeSkills []string, maxActive *int) (SkillActivation, error) {
	if c.closed {
		return SkillActivation{}, errors.New("SkillCatalog is closed")
	}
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
	p := map[string]any{"name": name, "content": content, "include_content": true}
	for k, v := range options {
		p[k] = v
	}
	return c.client.Invoke("skills.activation.format", p)
}

func (c *SkillCatalog) ActivateCurrent(name string, maxActive *int) (SkillActivation, error) {
	if c.closed {
		return SkillActivation{}, errors.New("SkillCatalog is closed")
	}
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
	if c.closed {
		return nil, errors.New("SkillCatalog is closed")
	}
	res, err := c.client.Invoke("skills.active", map[string]any{"handle": c.handle})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["active_skills"]), nil
}

func (c *SkillCatalog) DeactivateCurrent(name string) ([]string, error) {
	if c.closed {
		return nil, errors.New("SkillCatalog is closed")
	}
	res, err := c.client.Invoke("skills.deactivate", map[string]any{"handle": c.handle, "name": name})
	if err != nil {
		return nil, err
	}
	return toStringSlice(res["active_skills"]), nil
}

func (c *SkillCatalog) ActivationTransition(activeSkills []string, skillName string, maxActive *int, action string) (SkillActivationTransition, error) {
	if c.closed {
		return SkillActivationTransition{}, errors.New("SkillCatalog is closed")
	}
	if action == "" {
		action = "activate"
	}
	payload := map[string]any{"action": action, "active_skills": activeSkills, "skill_name": skillName}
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
	if subdir == "" {
		subdir = "references"
	}
	res, err := c.client.Invoke("skills.list_files", map[string]any{"skill_dir": skillDir, "subdir": subdir})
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

// HostObjectTable is a process-local object identity store; values stay inside Go.
type HostObjectTable struct {
	mu     sync.RWMutex
	values map[string]any
	seq    uint64
}

func NewHostObjectTable() *HostObjectTable {
	return &HostObjectTable{values: make(map[string]any)}
}

func (h *HostObjectTable) Count() int {
	h.mu.RLock()
	defer h.mu.RUnlock()
	return len(h.values)
}

func (h *HostObjectTable) Store(value any, refID string) string {
	h.mu.Lock()
	defer h.mu.Unlock()
	id := strings.TrimPrefix(refID, "$REF:")
	if id == "" {
		h.seq++
		id = fmt.Sprintf("ref_%d_%d", time.Now().UnixNano(), h.seq)
	}
	h.values[id] = value
	return "$REF:" + id
}

func (h *HostObjectTable) Get(ref string, defaultVal any) any {
	h.mu.RLock()
	defer h.mu.RUnlock()
	val, ok := h.values[strings.TrimPrefix(ref, "$REF:")]
	if !ok {
		return defaultVal
	}
	return val
}

func (h *HostObjectTable) Contains(ref string) bool {
	h.mu.RLock()
	defer h.mu.RUnlock()
	_, ok := h.values[strings.TrimPrefix(ref, "$REF:")]
	return ok
}

func (h *HostObjectTable) Delete(ref string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	key := strings.TrimPrefix(ref, "$REF:")
	if _, ok := h.values[key]; !ok {
		return false
	}
	delete(h.values, key)
	return true
}

func (h *HostObjectTable) Clear() {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.values = make(map[string]any)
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
	if o.closed {
		return "", errors.New("ObjectTable is closed")
	}
	return o.handle, nil
}

func (o *ObjectTable) Count() (int, error) {
	if o.closed {
		return 0, errors.New("ObjectTable is closed")
	}
	res, err := o.client.Invoke("data.object.len", map[string]any{"handle": o.handle})
	if err != nil {
		return 0, err
	}
	return int(toInt64(res["count"])), nil
}

func (o *ObjectTable) StoreText(text string) (string, error) {
	if o.closed {
		return "", errors.New("ObjectTable is closed")
	}
	res, err := o.client.Invoke("data.object.store", map[string]any{"handle": o.handle, "text": text})
	if err != nil {
		return "", err
	}
	return asString(res["reference"]), nil
}

func (o *ObjectTable) StoreBytes(raw []byte) (string, error) {
	if o.closed {
		return "", errors.New("ObjectTable is closed")
	}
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
	if o.closed {
		return nil, false, errors.New("ObjectTable is closed")
	}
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
	if o.closed {
		return nil, errors.New("ObjectTable is closed")
	}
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
	if o.closed {
		return false, errors.New("ObjectTable is closed")
	}
	res, err := o.client.Invoke("data.object.contains", map[string]any{"handle": o.handle, "reference": ref})
	if err != nil {
		return false, err
	}
	c, _ := res["contains"].(bool)
	return c, nil
}

func (o *ObjectTable) Clear() error {
	if o.closed {
		return errors.New("ObjectTable is closed")
	}
	_, err := o.client.Invoke("data.object.clear", map[string]any{"handle": o.handle})
	return err
}

func (o *ObjectTable) Delete(ref string) (bool, error) {
	if o.closed {
		return false, errors.New("ObjectTable is closed")
	}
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
	if b.closed {
		return "", errors.New("BlobTable is closed")
	}
	return b.handle, nil
}

func (b *BlobTable) StoreText(text string, mimeType string, filename string) (BlobData, error) {
	if b.closed {
		return BlobData{}, errors.New("BlobTable is closed")
	}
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
	if b.closed {
		return BlobData{}, errors.New("BlobTable is closed")
	}
	if mimeType == "" {
		mimeType = "application/octet-stream"
	}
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
	if b.closed {
		return nil, errors.New("BlobTable is closed")
	}
	res, err := b.client.Invoke("data.blob.get", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return nil, err
	}
	return toByteSlice(res["bytes"]), nil
}

func (b *BlobTable) Metadata(ref string) (map[string]any, error) {
	if b.closed {
		return nil, errors.New("BlobTable is closed")
	}
	res, err := b.client.Invoke("data.blob.metadata", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return nil, err
	}
	meta, _ := res["metadata"].(map[string]any)
	return meta, nil
}

func (b *BlobTable) Contains(ref string) (bool, error) {
	if b.closed {
		return false, errors.New("BlobTable is closed")
	}
	res, err := b.client.Invoke("data.blob.contains", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return false, err
	}
	c, _ := res["contains"].(bool)
	return c, nil
}

func (b *BlobTable) GetPath(ref string) (string, error) {
	if b.closed {
		return "", errors.New("BlobTable is closed")
	}
	res, err := b.client.Invoke("data.blob.path", map[string]any{"handle": b.handle, "reference": ref})
	if err != nil {
		return "", err
	}
	return asString(res["path"]), nil
}

func (b *BlobTable) Resolve(ref string) ([]byte, error) { return b.Get(ref) }

func (b *BlobTable) CacheStats() (BlobCacheStats, error) {
	if b.closed {
		return BlobCacheStats{}, errors.New("BlobTable is closed")
	}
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
	if b.closed {
		return errors.New("BlobTable is closed")
	}
	_, err := b.client.Invoke("data.blob.clear", map[string]any{"handle": b.handle})
	return err
}

func IsBlobHandle(ref string) bool { return strings.HasPrefix(ref, "$BLOB:") }

func (b *BlobTable) Delete(ref string) (bool, error) {
	if b.closed {
		return false, errors.New("BlobTable is closed")
	}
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
