# Go SDK for `ish`

Go bindings for the `ish-core` Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the versioned C ABI; Go loads the library, carries bytes across it and serves host callbacks. Every SDK of the project has the same public surface: one typed request in and one typed response out per operation, a blocking form `Name` and an async form `NameAsync`, an explicit client, and Rust's error message verbatim.

## Install

```sh
go get github.com/ish-harness/ish-harness/sdks/go
```

- Requires Go 1.26 or newer with `cgo` enabled.
- Needs the compiled `ish_core` shared library: `libish_core.dylib` (macOS), `libish_core.so` (Linux) or `ish_core.dll` (Windows). The Go module does not ship it; [build it from source](#building-from-source).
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
	client, err := ish.Open%%CLIENT%%(ish.ClientOptions{})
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
	"context"
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func main() {
	client, err := ish.Open%%CLIENT%%(ish.ClientOptions{})
	if err != nil {
		panic(err)
	}
	defer client.Close()

	name, prompt := "echo", "say hi"
	model := ish.BlockingModelHandler(func(ctx context.Context, request ish.HostModelRequest, chunks *ish.ModelChunks) (ish.ModelResponse, error) {
		answer := "done"
		return ish.ModelResponse{Content: &answer}, nil
	})
	handlers := ish.AgentHandlers{
		Tools: []ish.HostTool{{
			Descriptor: ish.ToolDescriptor{Name: &name},
			Handler: ish.BlockingToolHandler(func(ctx context.Context, name string, arguments any) (any, error) {
				return "echoed", nil
			}),
		}},
		Model: &model,
	}
	response, err := client.AgentRun(context.Background(), ish.AgentRunRequest{UserPrompt: &prompt}, handlers)
	if err != nil {
		panic(err)
	}
	fmt.Println(response.Content)
}
```

## Calls, async forms and cancellation

- Every operation is one method on `%%CLIENT%%` taking one request value and returning one response value; every method has an `Async` twin returning `*ish.Future[T]` (`Wait()` returns `(T, error)`).
- A call that can take host handlers or be cancelled takes a `context.Context` first; cancelling it cancels the Rust call.
- Optional request members are pointers. Enums are open string-backed types: Rust validates the value.

## Classes

Host classes (stores, workflows, policies, servers) are generated from the SDK description: `CreateX(client, request)` creates and owns a handle, `AttachX(client, handle)` takes ownership of a handle you hold, `BorrowX` wraps a handle another class owns. `HandleID()` returns the handle, `Close()` releases it (idempotent; later calls fail with Rust's `handle_closed` error).

## Streams

`client.AgentStream(ctx, request, handlers)` returns an `*ish.AgentStream`: `Iter()` is synchronous iteration, `AIter()` iterates over the async form, `Result()` waits for the run and `Close()` stops it early. Rust holds the demand state (`agent.stream.demand`).

## Host handlers

One handler type exists per callback kind (`ToolHandler`, `ModelHandler`, `LifecycleHandler`, `PolicyDecisionHandler`, `StorageHandler`, ...). Build one with `BlockingXHandler(f)` or `AsynchronousXHandler(f)`; a blocking call refuses an asynchronous handler with Rust's own error.

## Errors

Every failure is an `*ish.Error`-based class from the error catalogue (`ish.ClientClosedError`, `ish.InvalidArgumentError`, ...). `Error()` is Rust's message verbatim, `Code()` the stable code, `Details()` the details object and `Cause()` the host error that caused a failed callback.

## Native library and ABI

### Library lookup

The lookup is the same in every ISH SDK:

1. the path in `ClientOptions.NativeLibrary`, loaded as given;
2. the `ISH_NATIVE_LIBRARY` environment variable, which must name an existing file;
3. the bare library name (`libish_core.so`, `libish_core.dylib` or `ish_core.dll`) for the system loader.

The Go module bundles no library. One library is loaded per process: the first `Open%%CLIENT%%` decides, and a later path naming another file fails.

### ABI version check

`Open%%CLIENT%%` rejects a library whose ABI major differs from @ABI_MAJOR@ or whose minor is below @ABI_MINOR@.

## Building from source

From the repository root:

```sh
cargo build -p ish-core --release
```

## Generated code

Everything under `sdks/go/ish` and `sdks/go/native` (the library loader and the C binding included) is generated by `sdks/generator/generate.py` from the one SDK description; it is never edited by hand.

## Checks

```sh
cargo build -p ish-core --release
go -C sdks/go vet ./...
go -C sdks/go test ./tests/
```

## Links

- [C ABI specification](https://github.com/ish-harness/ish-harness/blob/main/sdks/c/README.md): the ABI contract and operation inventory
