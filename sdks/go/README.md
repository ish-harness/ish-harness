# Go SDK for `ish`

Go bindings for the `ish-core` Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the versioned C ABI; Go loads the library, carries bytes across it and serves host callbacks. Every SDK of the project has the same public surface: one typed request in and one typed response out per operation, a blocking form `Name` and an async form `NameAsync`, an explicit client, and Rust's error message verbatim.

## Install

```sh
go get github.com/ish-harness/ish-harness/sdks/go
```

- Requires Go 1.26 or newer with `cgo` enabled.
- Needs the compiled `ish_core` shared library: `libish_core.dylib` (macOS), `libish_core.so` (Linux) or `ish_core.dll` (Windows). The release bundles it for `linux/amd64`, `linux/arm64`, `darwin/arm64` and `windows/amd64` in one Go module per platform (`sdks/go/native/<goos>-<goarch>`), so `go get` downloads the library of your platform only and the SDK extracts it before loading; on any other platform [build it from source](#building-from-source) and set `ISH_NATIVE_LIBRARY`.
- The package to import is `github.com/ish-harness/ish-harness/sdks/go/ish`.

## Quick start

Call any Rust operation through its typed method. This needs no model provider:

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func main() {
	client, err := ish.NewIshClient(ish.ClientOptions{})
	if err != nil {
		panic(err)
	}
	defer client.Close()

	text := "hello"
	digest, err := client.CryptoSha256(ish.CryptoSha256Request{Text: &text})
	if err != nil {
		panic(err)
	}
	fmt.Println(digest.Sha256)
}
```

Run an agent with a host tool and a host model. The model handler answers with Rust's model response; the tool handler receives the arguments the model chose:

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func main() {
	client, err := ish.NewIshClient(ish.ClientOptions{})
	if err != nil {
		panic(err)
	}
	defer client.Close()

	prompt, toolName, toolDescription := "say hi", "echo", "Echo the input."
	model := ish.ModelHandler{}.Blocking(func(request ish.HostModelRequest, chunks *ish.ModelChunks, cancellation *ish.Cancellation) (ish.ModelResponse, error) {
		answer := "done"
		return ish.ModelResponse{Content: &answer}, nil
	})
	echo := ish.ToolHandler{}.Blocking(func(name string, arguments any, cancellation *ish.Cancellation) (any, error) {
		return "echoed", nil
	})
	handlers := ish.AgentHandlers{
		Tools: []ish.HostTool{{
			Descriptor: &ish.ToolDescriptor{Name: &toolName, Description: &toolDescription, Parameters: map[string]any{"type": "object"}},
			Handler:    &echo,
		}},
		Model: &model,
	}
	response, err := client.AgentRun(ish.AgentRunRequest{UserPrompt: &prompt}, handlers, nil)
	if err != nil {
		panic(err)
	}
	fmt.Println(*response.Content)
}
```

## Calls, async forms and cancellation

- Every operation is one method on `IshClient` taking one request value and returning one response value; every method has an `Async` twin returning a future whose `Wait()` returns `(T, error)` (the future type is unexported: use it through `Wait()`).
- An operation Rust declares cancellable (`AgentRun`, `AgentStream`, `EventsPoll`, the MCP transport calls, `Sandbox.Execute`, ...) takes an optional last `*ish.Cancellation` (`nil` for none). `ish.NewCancellation()` makes one; `Cancel()`, `IsCancelled()`, `Wait(timeout)` and `OnCancel(fn)` (returns the unsubscribe function) are its whole surface. No public signature takes a `context.Context`.
- Optional request members are pointers. Enums are open string-backed types: Rust validates the value.

## Classes

Host classes (stores, workflows, policies, servers) are generated from the SDK description: `ish.X{}.Create(client, request)` creates and owns a handle, `ish.X{}.Attach(client, handle)` takes ownership of a handle you hold, `ish.X{}.Borrow(client, handle)` wraps a handle another class owns (each with a `CreateAsync`/`AttachAsync` form). `HandleID()` returns the handle, `Close()` releases it (idempotent; later calls fail with Rust's `handle_closed` error).

## Streams

`client.AgentStream(request, handlers, nil)` returns an `*ish.AgentStream`: `Iter()` is synchronous iteration, `AIter()` iterates over the async form, `Result()` waits for the run and `Close()` stops it early. Rust holds the demand state (`agent.stream.demand`).

## Host handlers

One handler type exists per callback kind (`ToolHandler`, `ModelHandler`, `LifecycleHandler`, `PolicyDecisionHandler`, `StorageHandler`, ...). Build one with `ish.XHandler{}.Blocking(f)` or `ish.XHandler{}.Asynchronous(f)` (the asynchronous function starts the work and returns the function that awaits its result); a blocking call refuses an asynchronous handler with Rust's own error.

## Errors

Every failure is an `*ish.Error`-based class from the error catalogue (`ish.ClientClosedError`, `ish.InvalidArgumentError`, ...). `Error()` is Rust's message verbatim, `Code()` the stable code, `Details()` the details object and `Cause()` the host error that caused a failed callback.

## Native library and ABI

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The explicit path given to the client (`NativeLibrary` in its options), trimmed; blank is none. It must name an existing regular file.
2. The `ISH_NATIVE_LIBRARY` environment variable, trimmed; blank is none. It must name an existing regular file.
3. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the platform module's root (`native/<os>-<arch>/<file>` embedded with `go:embed` in the per-platform module of the build, extracted to a content-addressed temporary file before loading).
4. The platform file name (`libish_core.so`, `libish_core.dylib` or `ish_core.dll`) for the system loader.

A path in step 1 or 2 that is not an existing regular file fails with `library_not_found` (detail `path`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

A process loads one library: the first load decides, and a later explicit path naming a different file fails with `library_already_loaded` (details `loaded` and `asked`).

| OS | Architecture | Bundled copy |
| --- | --- | --- |
| linux | x86_64 | `native/linux-x86_64/libish_core.so` |
| linux | aarch64 | `native/linux-aarch64/libish_core.so` |
| macos | x86_64 | `native/macos-x86_64/libish_core.dylib` |
| macos | aarch64 | `native/macos-aarch64/libish_core.dylib` |
| windows | x86_64 | `native/windows-x86_64/ish_core.dll` |
| windows | aarch64 | `native/windows-aarch64/ish_core.dll` |

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 3.

The releases bundle `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`; the other rows are recognised, but no release carries them.

### ABI version check

`NewIshClient` rejects a library whose ABI major differs from 4 or whose minor is below 4.0.

## Building from source

The generated sources (`ish/`, `internal/native/`, `native/` and `go.mod`) are not committed to the repository; the release tag carries them. From a repository checkout, generate them first, then build the native library, from the repository root:

```sh
python3 sdks/generator/generate.py
cargo build -p ish-core --release
```

## Generated code

Everything under `sdks/go/ish` and `sdks/go/internal/native` (the library loader and the C binding included) is generated by `sdks/generator/generate.py` from the one SDK description; it is never edited by hand.

## Checks

```sh
cargo build -p ish-core --release
go -C sdks/go vet ./...
go -C sdks/go test ./tests/
```

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md): the ABI contract and operation inventory
