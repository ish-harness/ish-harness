# ish-context

Context memory, inverted-postings BM25 search, and skill discovery for `ish-harness`.

## Features
- **Bm25Index**: Consolidated single-lock inverted-postings index for fast lexical retrieval across agent transcripts; JSON document metadata is stored and returned by the Rust index itself.
- **SkillCatalog**: Single-lock YAML-frontmatter skill parser and discovery catalog.
- **ContextMemory**: Scoped SQLite memory store with persistence and session namespaces.
