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

### Library lookup

The first step that yields a path decides, in this order, identically in every ISH SDK:

1. The `ISH_NATIVE_LIBRARY` environment variable, trimmed of ASCII white space at both ends (space, tab, line feed, vertical tab, form feed, carriage return, and nothing else); blank is none. It must name an existing regular file by an absolute path; a relative one is `library_not_found`, so nothing is ever loaded from the current folder. The SDKs have no client or options object, so this is the only way to name a library.
2. The copy bundled with the package, when it exists: `native/<os>-<arch>/<file>` under the platform module's root (`native/<os>-<arch>/<file>` embedded with `go:embed` in the per-platform module of the build, extracted before loading: see Extraction).

The library is always loaded by the absolute path of the file found, never by a bare file name that the system loader would search for (on Windows and macOS that search includes the current folder, where a planted library could wait). On a platform with no bundled copy, set `ISH_NATIVE_LIBRARY`.

A path in step 1 that is not an existing regular file fails with `library_not_found` (detail `path`), and so does a lookup where neither step finds a file (detail `path`: the platform file name, `libish_core.so`, `libish_core.dylib` or `ish_core.dll`). The system loader refusing a file is `library_load_failed` (detail `path`) and a missing entry point is `library_symbol_missing` (detail `symbol`). Rust's own answer to `ish_ffi_abi_check` is `library_abi_mismatch`.

The library is loaded once, on first use, and stays loaded for the process. A library that passes no answer to the ABI check fails with `native_null`, and one whose answer is not an envelope with `envelope_malformed`; the SDK words both itself and does not ask that library again.

#### Extraction

- The bundled copy is extracted to `<base>/native/<abi>-<sha256>/<file>`: the path depends only on the content, so every process gets the same file.
- `<base>` is the cache base: the first of `ISH_CACHE_DIR`, `LOCALAPPDATA` on Windows, `~/Library/Caches` on macOS, `XDG_CACHE_HOME`, `~/.cache`, `XDG_RUNTIME_DIR` that is set, with `ish` added (the folder the core's job supervisor caches under). A cache base that cannot be used (a read-only home, a folder that fails the check below) is left as it is and the temporary base is used instead: `<temporary directory>/ish-<user>`, `<user>` being the user id on Unix and, on Windows, the security identifier (SID) that owns the process's new files. When that fails too, the failure is the cache base's (`library_load_failed`, details `path`).
- Every folder from the base down, and the file, must be real (a symbolic link, a Windows junction or any other reparse point is refused before its owner is read) and belong to the current user, and no other user may be able to write it: on Unix no group or other write bit; on Windows no allow entry in its access list for anyone but the owner.
- The folder a base is in must not let another user swap the base after it was checked. On Unix it belongs to the current user or root, and has the sticky bit (as `/tmp` has) or no group or other write bit. On Windows it belongs to the current user or the system's own accounts (SYSTEM, the Administrators group, TrustedInstaller), and no one else may delete or rename what is in it, rename it, or change its access list or owner; adding to it is allowed (as in `C:\Windows\Temp`, which is also accepted when its access list may not be read, as an ordinary user may not). A base in any other folder is refused, and nothing is created in it. The folders further up are not checked.
- The cache base is shared with the core, so the loader checks it and never changes its mode or access list; on Windows its list may also allow SYSTEM and the Administrators group. An entry for OWNER RIGHTS counts as one for the owner.
- The folders that are the loader's alone (`native`, `<abi>-<sha256>` and the temporary base) are created owner-only; on Windows one whose list allows anyone else is given a protected list with one entry, full access for the owner, which nothing inherited from its parent can widen. On Unix no mode is ever changed.
- The sha256 of the bundled bytes is computed once, for the folder name; a file already there is reused when its bytes equal the bundled bytes, else the bytes are written to a temporary file of the process's own and renamed into place; on Unix the rename replaces in one step, so processes that start together never find the file missing; on Windows none replaces a file that holds the bytes. Every start reads the whole extracted file to compare it. A process stopped while it writes leaves its temporary `part-*.tmp` file there; the loaded library removes it once it was last written more than a day before the machine started.

| OS | Architecture | Bundled copy |
| --- | --- | --- |
| linux | x86_64 | `native/linux-x86_64/libish_core.so` |
| linux | aarch64 | `native/linux-aarch64/libish_core.so` |
| macos | x86_64 | `native/macos-x86_64/libish_core.dylib` |
| macos | aarch64 | `native/macos-aarch64/libish_core.dylib` |
| windows | x86_64 | `native/windows-x86_64/ish_core.dll` |
| windows | aarch64 | `native/windows-aarch64/ish_core.dll` |

The operating system is `windows`, `macos` or else `linux`. The architecture is `x86_64` (`x86_64`, `amd64`, `x64`) or `aarch64` (`aarch64`, `arm64`); any other processor finds nothing in step 2.

The releases bundle `linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`; the other rows are recognised, but no release carries them.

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
