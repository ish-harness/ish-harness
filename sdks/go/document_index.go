package ish

import "errors"

// DocumentIndex is a standalone Rust index for an immutable document source.
type DocumentIndex struct {
	client *IshClient
	handle string
}

// NewDocumentIndex creates a Rust index and lets Rust detect the source format.
func NewDocumentIndex(client *IshClient, source string) (*DocumentIndex, error) {
	return newDocumentIndex(client, map[string]any{"source": source})
}

// NewDocumentIndexWithFormat creates a Rust index with a source format hint.
func NewDocumentIndexWithFormat(client *IshClient, source, formatHint string) (*DocumentIndex, error) {
	return newDocumentIndex(client, map[string]any{"source": source, "format_hint": formatHint})
}

func newDocumentIndex(client *IshClient, request map[string]any) (*DocumentIndex, error) {
	if client == nil {
		return nil, errors.New("client must not be nil")
	}
	result, err := client.Invoke("document_index.create", request)
	if err != nil {
		return nil, err
	}
	handle, _ := result["handle"].(string)
	if handle == "" {
		return nil, errors.New("Rust did not return a document index handle")
	}
	return &DocumentIndex{client: client, handle: handle}, nil
}

// Inspect describes the source format, structure, and size.
func (idx *DocumentIndex) Inspect() (string, error) {
	return documentIndexOutput(idx.client.Invoke("document_index.inspect", map[string]any{"handle": idx.handle}))
}

// Search retrieves source passages, using the Rust default when limit is nil.
func (idx *DocumentIndex) Search(query string, limit *int) (string, error) {
	request := map[string]any{"query": query}
	if limit != nil {
		request["limit"] = *limit
	}
	request["handle"] = idx.handle
	return documentIndexOutput(idx.client.Invoke("document_index.search", request))
}

// Compare retrieves labeled alternatives, using the Rust default when limitEach is nil.
func (idx *DocumentIndex) Compare(queries []DocumentQuery, limitEach *int) (string, error) {
	request := map[string]any{"queries": queries}
	if limitEach != nil {
		request["limit_each"] = *limitEach
	}
	request["handle"] = idx.handle
	return documentIndexOutput(idx.client.Invoke("document_index.compare", request))
}

// DocumentReadOptions controls a line read, a structured path read, or a full read.
type DocumentReadOptions struct {
	StartLine *int   `json:"start_line,omitempty"`
	EndLine   *int   `json:"end_line,omitempty"`
	Path      string `json:"path,omitempty"`
	Full      *bool  `json:"full,omitempty"`
}

// Read retrieves part of the source or the full source.
func (idx *DocumentIndex) Read(options DocumentReadOptions) (string, error) {
	result, err := idx.client.Invoke("document_index.read", struct {
		Handle string `json:"handle"`
		DocumentReadOptions
	}{Handle: idx.handle, DocumentReadOptions: options})
	return documentIndexOutput(result, err)
}

// Stats reports the Rust index's retrieval counters.
func (idx *DocumentIndex) Stats() (map[string]any, error) {
	return idx.client.Invoke("document_index.stats", map[string]any{"handle": idx.handle})
}

// Close releases the Rust index handle.
func (idx *DocumentIndex) Close() error {
	_, err := idx.client.Invoke("handle.close", map[string]any{"handle": idx.handle})
	return err
}

func documentIndexOutput(result map[string]any, err error) (string, error) {
	if err != nil {
		return "", err
	}
	output, _ := result["output"].(string)
	return output, nil
}
