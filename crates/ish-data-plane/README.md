# ish-data-plane

Content-addressed virtual memory, secret masking, and data security policies for `ish-harness`.

## Features
- **BlobTable**: 64 MiB FIFO in-memory cached content-addressed storage backed by SHA-256 disk persistence (`$BLOB:`).
- **ObjectTable**: Bounded capacity in-memory object storage with FIFO eviction (`$DATA:`).
- **SecretMasker**: Consolidated single-lock secret unmasking with prefix restoration.
- **DataPlanePolicy**: Dynamic tool-level and agent-level access control with PII/secret regex sanitization.
