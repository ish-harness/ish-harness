# Go SDK for `ish`

Go bindings for the `ish-core` Rust runtime. Agents, tools, workflows, storage and policy all run in Rust through the versioned C ABI; Go loads the library, carries bytes across it and serves host callbacks. Every SDK of the project has the same public surface: one typed request in and one typed response out per operation, a blocking form `Name` and an async form `NameAsync`, no client to open, and Rust's error message verbatim.

## Install

```sh
go get github.com/ish-harness/ish-harness/sdks/go
```

- Requires Go 1.26 or newer with `cgo` enabled.
- Needs the compiled `ish_core` shared library: `libish_core.dylib` (macOS), `libish_core.so` (Linux) or `ish_core.dll` (Windows). The release bundles it for `linux/amd64`, `linux/arm64`, `darwin/arm64` and `windows/amd64` in one Go module per platform (`sdks/go/native/<goos>-<goarch>`), so `go get` downloads the library of your platform only and the SDK extracts it before loading; on any other platform [build it from source](#building-from-source) and set `ISH_NATIVE_LIBRARY`.
- The package to import is `github.com/ish-harness/ish-harness/sdks/go/ish`.

## Quick start

There is no client to open, pass or close. A tool is a plain function, and an agent is a value built from its members. A class that holds a native object (`ish.Sandbox`, `ish.Context`, ...) is built by its constructor, which creates the object at once. This needs a configured model provider (here OpenAI, with `OPENAI_API_KEY` set):

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func getWeather(args map[string]any, _ *ish.Cancellation) (any, error) {
	return fmt.Sprintf("Sunny in %v", args["city"]), nil
}

func main() {
	weather := ish.Tool{Name: "get_weather", Description: "Current weather for a city.", Parameters: "city: string", Function: getWeather}
	agent := ish.Agent{
		Name:         new("assistant"),
		Model:        "openai:gpt-4o",
		Instructions: new("You are a helpful assistant."),
		Tools:        []ish.Tool{weather},
	}

	result, err := agent.Run("What's the weather in Oslo?")
	if err != nil {
		panic(err)
	}
	fmt.Println(result.Content)
	next, err := agent.RunWith("And tomorrow?", types.AgentRunRequest{History: result.History})
	if err != nil {
		panic(err)
	}
	fmt.Println(next.Content)
}
```

The model is a `provider:model` string. An agent does not remember the conversation between runs: pass `History`, or a session id with persistence. Go has no async functions, so an async tool is the same `ish.Tool` with `IsAsync: true`, whose function starts the work and returns what awaits it; `RunAsync` returns an `*ish.Future` whose `Wait()` returns the result:

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func lookupPrice(args map[string]any, _ *ish.Cancellation) (any, error) {
	return map[string]any{"item": args["item"], "price": 240.0}, nil
}

func main() {
	price := ish.Tool{Name: "lookup_price", Description: "Look up an item's list price.", Parameters: "item: string",
		Function: lookupPrice, ReadOnly: new(true), IsAsync: true}
	agent := ish.Agent{Model: "openai:gpt-4o", Tools: []ish.Tool{price}}

	result, err := agent.RunAsync("What is 15% off the lamp?").Wait()
	if err != nil {
		panic(err)
	}
	fmt.Println(result.Content)
}
```

## Calls, async forms and cancellation

- A value class (`ish.Agent`, `ish.Tool`, ...) is built from its members as a struct literal of plain values. A class that holds a native object is built by `ish.NewType(required..., opts ish.TypeOptions) (*ish.Type, error)`: required members are positional, the optional members are the fields of the options value, which is always passed (`ish.TypeOptions{}` for none), and a class with no members has a zero-argument constructor (`ish.NewMetrics()`). Construction runs Rust's create, so an invalid configuration fails there with Rust's error; `Close()` is idempotent and a later call fails with `handle_closed`. The options value is `ish.HttpServerOptionsInit` for `ish.HttpServer`, whose `...Options` name is a request type. An empty value means not set (`omitzero`); a member whose Rust default is not the empty value (such as `RootDir`, default `.`, or `MaxTurns`), a number or boolean with no declared default (such as `ReadOnly`), and an object with a required member (such as `Container`), is a pointer, written `new("./work")`, `new(12)` or `new(true)`. Required members are positional in calls and constructors (`ish.Tool` carries them as fields).
- A zero value (`""`, `0`, `false`) on a member that is not a pointer is not sent and means "not set", so Rust applies its default: `Model: ""` runs the configured default model. This holds in every SDK for an empty text. A value read from the environment that must be present is checked before the configuration is built: an empty one is left out, not refused. A member whose empty, zero or false value differs from leaving it unset is a pointer, written `new("")`, `new(false)` or `new(12)`.
- Every method has an `Async` twin returning an `*ish.Future[T]` (an exported generic type) whose `Wait()` returns `(T, error)`. Optional members of a call go in the `With` form, which takes the request as a struct literal (`agent.RunWith("And tomorrow?", types.AgentRunRequest{History: result.History})`).
- Stateless classes are package values called directly: `ish.Security`, `ish.CodeEvaluator`, `ish.Evaluation`, `ish.Decisions`, `ish.Web`, `ish.Trace` (`ish.CodeEvaluator.Eval("2 + 2")`).
- `ish.NewCancellation()` returns a `Cancellation` and an error (the library could not be loaded); `Cancel()` (returns an error), `IsCancelled()`, `Wait(timeout)` and `OnCancel(fn)` (returns the unsubscribe function, which returns an error, and an error) are its whole surface. A callback that panics when Rust cancels a request is a warning, and the other callbacks run. It is a member of the per-run request. No public signature takes a `context.Context`.
- Request and response types live in `ish/types` and errors in `ish/errors`. Enums are open string-backed types: Rust validates the value.

## Streams

`agent.Stream(prompt)` returns an `*ish.AgentStream`: `Events()` is synchronous iteration (`for event, err := range stream.Events()`): each event comes with a nil error, and an error from a pull comes once and closes the stream. `Result()` waits for the run and `Close()` stops it early. Rust holds the demand state. `defer stream.Close()` throws the returned error away; `defer func() { err = errors.Join(err, stream.Close()) }()` is how a failed close reaches the caller.

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	"github.com/ish-harness/ish-harness/sdks/go/ish/types"
)

func main() {
	agent := ish.Agent{Model: "openai:gpt-4o"}
	cancellation, err := ish.NewCancellation()
	if err != nil {
		panic(err)
	}
	stream, err := agent.StreamWith("Plan a trip to Oslo.", types.AgentRunRequest{Cancellation: cancellation})
	if err != nil {
		panic(err)
	}
	for event, err := range stream.Events() {
		if err != nil {
			panic(err)
		}
		fmt.Println(event.EventType)
	}
	result, err := stream.Result()
	if err != nil {
		panic(err)
	}
	fmt.Println(result.Content)
}
```

## Sessions

`Agent.StartSession()` keeps a conversation with permissions, modes, background jobs, undo and an event log. `Agent.ServeAcp()` serves sessions to editors and `Agent.ServeHttp()` to HTTP clients. See [Sessions while a turn runs](https://github.com/ish-harness/ish-harness/blob/main/docs/session-turns.md).

## State, policy and servers

```go
package main

import (
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
)

func main() {
	context, err := ish.NewContext(ish.ContextOptions{})
	if err != nil {
		panic(err)
	}
	memory, err := ish.NewMemory(ish.MemoryOptions{})
	if err != nil {
		panic(err)
	}
	sandbox, err := ish.NewSandbox(ish.SandboxOptions{RootDir: new("./work")})
	if err != nil {
		panic(err)
	}
	persistence, err := ish.NewPersistence(ish.PersistenceOptions{Path: "ish.db"})
	if err != nil {
		panic(err)
	}
	_ = ish.Agent{Model: "openai:gpt-4o", Context: context, Memory: memory, Sandbox: sandbox, Persistence: persistence}

	if _, err := context.Set("plan", map[string]any{"steps": 3}); err != nil {
		panic(err)
	}
	plan, err := context.Get("plan")
	if err != nil {
		panic(err)
	}
	fmt.Println(plan)
	if err := memory.Store("policy", "All changes need a review."); err != nil {
		panic(err)
	}

	weather := ish.Tool{Name: "get_weather", Description: "Current weather for a city.", Parameters: "city: string",
		Function: func(map[string]any, *ish.Cancellation) (any, error) { return "Sunny", nil }}
	server, err := ish.NewHttpServer([]ish.Tool{weather}, ish.HttpServerOptionsInit{})
	if err != nil {
		panic(err)
	}
	started, err := server.Start()
	if err != nil {
		panic(err)
	}
	fmt.Println(started)
	controlPlane, err := ish.NewControlPlaneServer(ish.ControlPlaneServerOptions{Port: 8787})
	if err != nil {
		panic(err)
	}
	status, err := controlPlane.Status()
	if err != nil {
		panic(err)
	}
	fmt.Println(status)
}
```

## Errors

Every failure is an `*ish.Error`-based class from the error catalogue, in `ish/errors` (`errors.ApprovalRequiredError`, `errors.InvalidArgumentError`, ...). `Error()` is Rust's message verbatim, `Code()` the stable code, `RawDetails()` the details object (a class with documented members also has them typed, in `Details`) and `Cause()` the host error that caused a failed callback. Check a class with `errors.AsType` (Go 1.26).

```go
package main

import (
	"errors"
	"fmt"

	"github.com/ish-harness/ish-harness/sdks/go/ish"
	isherrors "github.com/ish-harness/ish-harness/sdks/go/ish/errors"
)

func main() {
	deleteFiles := ish.Tool{Name: "delete_files", Description: "Delete files.", Parameters: "path: string", RequiresApproval: true,
		Function: func(map[string]any, *ish.Cancellation) (any, error) { return "deleted", nil }}
	_, err := ish.Agent{Model: "openai:gpt-4o", Tools: []ish.Tool{deleteFiles}}.Run("Delete the files in /tmp/demo.")
	if approval, ok := errors.AsType[*isherrors.ApprovalRequiredError](err); ok && approval.Details != nil {
		fmt.Println("needs approval:", approval.Details.Reason)
	}
}
```

## Native library and ABI

@LIBRARY_LOOKUP@

### ABI version check

The first call rejects a library whose ABI major differs from 6 or whose minor is below 6.0.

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
