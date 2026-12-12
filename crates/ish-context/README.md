# ish-context

Context memory, inverted-postings BM25 search, and skill discovery for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-context
```

## Features

- **Bm25Index**: Consolidated single-lock inverted-postings index for fast lexical retrieval across agent transcripts; JSON document metadata is stored and returned by the Rust index itself.
- **SkillCatalog**: Single-lock YAML-frontmatter skill parser and discovery catalog.
- **MemoryStore**: Scoped in-process memory store with a default scope. `ish-core` adds durability through `ish-storage` application records when a persistence handle and a namespace are supplied.
- **ContextStore**: Shared working-state store with progressive document reads, search and patching.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-context)
