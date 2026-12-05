# Cross-SDK Functional Migration Matrix

This matrix answers whether an application can move between Python, TypeScript,
Go, C#, and Java without losing a **shared portable ISH capability**. It compares
behavior, not method names or syntax.

## Historical pairwise result (2026-12-04)

Each off-diagonal cell means: the source and target SDK produced the same
canonical result for the portable behavior exercised by the strict conformance
suite. The suite also runs Rust as the behavioral baseline, so agreement is
checked through the shared Rust implementation rather than by comparing wrapper
code alone.

| From \\ To | Python | TypeScript | Go | C# | Java |
|---|---|---|---|---|---|
| **Python** | — | Same tested portable behavior | Same tested portable behavior | Same tested portable behavior | Same tested portable behavior |
| **TypeScript** | Same tested portable behavior | — | Same tested portable behavior | Same tested portable behavior | Same tested portable behavior |
| **Go** | Same tested portable behavior | Same tested portable behavior | — | Same tested portable behavior | Same tested portable behavior |
| **C#** | Same tested portable behavior | Same tested portable behavior | Same tested portable behavior | — | Same tested portable behavior |
| **Java** | Same tested portable behavior | Same tested portable behavior | Same tested portable behavior | Same tested portable behavior | — |

The evidence for this historical checkpoint is `/tmp/ish-conformance-sdk-removal-final.json`; its operation and declaration totals reflect that run, not the current inventories:

- 150 shared cases ran through Rust and all five SDKs (900/900 SDK-case checks).
- Zero case errors; `sdk_behavioral_identity_complete` is `true`.
- 361 ABI operations and 2,574 validation probes per SDK completed.
- All 5,677 SDK declarations and 2,330 Rust declarations are mapped; neither
  inventory has unmapped declarations.
- The static source-ownership checker passes with 1,871 explicit SDK-to-bridge-
  to-Rust source records.

## What this does and does not guarantee

For the portable behavior covered by the Rust operations and conformance cases,
moving Python agent logic to Java does not remove an identified agent capability.
The same conclusion applies to each of the 20 directed SDK-to-SDK moves shown in
the table. All SDKs reach the shared Rust operation surface; typed wrappers and
convenience methods are not identical.

This is not a promise that an application can be copied unchanged or that every
public method has identical ergonomics. Public declaration counts differ because
languages expose different overloads, types, and host adapters. A migration must
translate callback signatures, JSON/DTO conversion, async scheduling and
cancellation, handle ownership, and language-native transport setup. The
conformance inventory also identifies raw HTTP framing as a transport boundary:
host servers can reject or normalize malformed wire input before Rust sees it.

The suite exercises a broad shared contract, not every possible value or every
application path. The ownership checker statically links declarations to source
paths; it does not prove arbitrary dynamic callback behavior. Thus the supported
conclusion is: **no unique portable capability was found in any SDK during this
audit, and all tested portable behaviors match the shared Rust baseline.** It is
not a claim that the public surfaces are identical or that untested behavior is
formally proven equivalent.
