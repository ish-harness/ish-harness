# Phase 3: generate every SDK from the canonical surface

Phase 3 replaces the five public-layer definitions with one reader of
`surface.json`. It does not move behavior back into generators.

1. Add a typed `SurfaceSpec` loader that validates `surface.json` against
   `schema.json`, verifies every referenced operation against the ABI manifest,
   and rejects duplicate objects/features or non-snake-case identifiers.
2. Make the Python, TypeScript, Go, C#, and Java targets consume the same object,
   member, option, handler, form, and error records. Target code owns only
   mechanical casing, native types, cancellation primitives, async/stream
   syntax, callback bridges, JSON conversion, and handle lifetime.
3. Emit every run, stream, SSE, and policy entry point from the one
   `agent_request` contract. Each form calls `agent.request.compose`, then the
   existing Rust run/stream entry point; no target assembles a different request.
4. Generate value types, builders, list/single registration overloads, sync and
   async handlers, blocking/async calls, pull/callback streams, and cancellation
   forms directly from each feature's required forms. Remove the corresponding
   per-language spec/template definitions only after its generated replacement
   has identical canonical coverage.
5. Generate native error types from the Rust error catalog and operation
   references. Bindings must select errors by stable code and preserve Rust's
   message/details.
6. Change `check_sdk_feature_parity.py` from a union discoverer into a check that
   every language realizes `surface.json`. Keep the public locks as rendered API
   snapshots, not as separate authorities.
7. Add generator snapshot tests for representative constructors, fields,
   callbacks, streams, cancellation, and errors in all five languages, then run
   generated drift, API locks, feature parity, source ownership, wrapper-only,
   complete conformance, and each SDK's native test suite.

Migration should proceed by complete canonical objects (including all forms),
not language-by-language, so no intermediate commit creates a new surface gap.

## Carried over from PR 17 review
- Typed lifecycle requests: `metrics.on_lifecycle` and `otel.exporter.on_lifecycle` take `request` as an untyped
  object in the ABI schema, so TypeScript's `onLifecycle` accepts only `JsonObject` and rejects the SDK's own
  `LifecycleRequest` interface. Point the schema at the lifecycle request type so every SDK gets a typed parameter.
- Rebase onto merged PR 17: fleet close now waits for cancelled host handlers; Java callback methods use the bare
  name for the blocking form and `<name>Async` for the future; Python requests encode SDK value types.
