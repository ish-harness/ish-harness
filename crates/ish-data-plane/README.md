# ish-data-plane

Content-addressed virtual memory, secret masking, and data security policies for `ish-harness`.

## Install

This crate is an internal building block of ISH. Most applications depend on the [`ish-harness`](https://crates.io/crates/ish-harness) facade, which builds on it through `ish-core`. To use it directly:

```bash
cargo add ish-data-plane
```

## Features

- **BlobTable**: 64 MiB FIFO in-memory cached content-addressed storage backed by SHA-256 disk persistence (`$BLOB:`).
- **ObjectTable**: Bounded capacity in-memory object storage with FIFO eviction (`$DATA:`).
- **SecretMasker**: Consolidated single-lock secret unmasking with prefix restoration.
- **DataPlanePolicy**: Dynamic tool-level and agent-level access control with PII/secret regex sanitization.

## Links

- [Repository README](https://github.com/ish-harness/ish-harness)
- [Crate source](https://github.com/ish-harness/ish-harness/tree/main/crates/ish-data-plane)
