# Canonical SDK surface

`surface.json` is the one language-neutral public API contract for Python,
TypeScript, Go, C#, and Java. `inventory.json` preserves the evidence used to
form that union: current SDK presence, public-lock declarations, Rust ownership
paths, and the classification of every feature found in only one SDK.

Regenerate both files with:

```bash
(surface.json is maintained by hand; build_surface.py was removed with the legacy source-ownership map)
```

The builder imports `check_sdk_feature_parity.py`; canonicalization therefore
has exactly the same rules as the parity gate. A generated SDK may not add a
member override or exception that is absent from this directory.

## Naming

Every canonical identifier is `snake_case`. Language spelling is mechanical:

- Python uses `snake_case`.
- TypeScript uses `camelCase` for values/members and `PascalCase` for types.
- Go uses exported `PascalCase` and conventional `NewType` constructors.
- C# uses `PascalCase`, with `I` only for emitted interfaces.
- Java uses `camelCase` for values/members and `PascalCase` for types.

Initialisms do not get per-member exceptions; the emitter applies one shared
word tokenizer and each target's casing rule.

## Forms and ownership

Forms in the spec are a union, never a menu. Every SDK emits each listed
blocking/async, pull/callback stream, list/single registration, handler, and
cancellable form. Cancellation maps only to the language-native primitive.
Host callbacks may be sync or async when the form says so.

Options are canonical request fields. Omission is preserved across the binding.
The `rust_defaults` entries are references to the Rust operation schema or
implementation and deliberately contain no copied default values. Validation,
normalization, routing, policy, orchestration, and error selection live in Rust.
SDKs may marshal values, bridge host callbacks/async/cancellation, expose native
stream iterators, and manage handles.

`agent_request_contract` fixes one request shape for `Agent` and `IshClient`
across run, stream, SSE stream, and policy calls. The Rust
`agent.request.compose` returns the ready-to-run request: it takes the facts the host reports about what was registered
(the `host` member) and does the portable planning and validation itself.

Errors use the stable codes in
`crates/ish-core/schemas/error-codes.json`; bindings only select the generated
native exception/error type for the returned code.

## Inventory decisions

One-SDK declarations are retained unless there is evidence that they are a
pure alias or a no-op. The present audit found no such removable declaration:
unique data contracts and host adapters are real portable surface requirements,
and unique helpers already backed by an ABI operation retain that behavior.
Object-protocol methods, language error protocol methods, and built-in-only
type aliases are already excluded by the parity normalizer and therefore are
not canonical features.
