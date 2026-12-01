# ish-py

`ish-py` provides zero-overhead PyO3 native Rust extension bindings for the Python SDK (`sdks/python`).

## Overview

`ish-py` bridges Python async agent definitions directly to the native Rust `ish-core` runtime:

- **`NativeRunner`**: Asynchronous PyO3 execution wrapper exposing `run`, `run_sync`, and streaming event loops to Python.
- **`NativeBlobTable` & `NativeObjectTable`**: Content-addressed virtual memory buffers and byte-bounded caches shared between Python host code and the Rust engine.
- **`NativeSqliteWalLogger`**: SQLite WAL persistence logging with session histories and checkpoints.
- **`NativeMcpClient`**: Native async stdio and HTTP client transports for the Model Context Protocol.
- **`NativeEvaluation`**: Direct zero-copy evaluation gates eliminating JSON string trampolining.

## Building & Installing

```bash
# Build and install into active Python virtual environment
cd sdks/python && uv run --extra dev maturin develop
```
