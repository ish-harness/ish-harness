# SDK generator

All six SDKs (`sdks/python`, `sdks/typescript`, `sdks/go`, `sdks/csharp`, `sdks/java` and the Rust crate `crates/ish-harness`) have the same public API, behaviour and
functionality, and none of them contains hand-written SDK code. Rust decides everything; each SDK is the thinnest generated glue
over the C ABI (`sdks/c`). This directory holds the generator that writes them, and the gates that keep the output and the
Rust core in step.

Generated output is not committed, except each SDK's README and the API locks in `api/`. Run `python3 sdks/generator/generate.py` once after cloning
and after every generator or Rust-core change; `generate.py --check` writes nothing and fails when a generator fails, a committed
output differs, or an SDK source file exists that the generator did not write.

## Pipeline

1. `targets/c_abi.py` reads `crates/ish-core/src` and writes `sdks/c/include/ish.h` and `sdks/c/abi/operations.json`.
2. `describe/build.py` combines the ABI manifest, the Rust-published schemas, the error catalogue and `describe/runtime.json` into one
   language-neutral description, `describe/api.json` (the package version comes from the Cargo workspace).
3. `emit/` turns the description into source text for one language each (`emit/<lang>.py`, `emit/<lang>_classes.py`,
   `emit/<lang>_native.py`, `emit/<lang>_util.py`), with the fixed runtime files of each SDK under `emit/<lang>/`. `emit/facade_tests.py`,
   `emit/envelope_tests.py`, `emit/native_tests.py` and `emit/typing_tests.py` write the generated tests every SDK runs.
4. `targets/<lang>.py` names the files of one SDK (its output directory, the directories in which every file must be generated, the
   committed files) and calls the emitter; `targets/*_runner.py` writes each SDK's conformance runner, and `targets/native_library.py`
   the one native-library lookup every SDK shares.
5. `generate.py` runs the targets in that order.

## Layout

| Path | What |
|---|---|
| `generate.py`, `targets/` | the driver and one target per SDK |
| `describe/` | the description builder (`build.py`, `typemodel.py`), `runtime.json` and the built `api.json` |
| `emit/` | the emitters and each language's runtime template files |
| `api/` | the API lock of each SDK (`python.txt`, `typescript.txt`, `go.txt`, `csharp.txt`, `java.txt`, `rust.txt`), written from the SDK's own compiled or imported public API |
| `glue.json` | the declared glue of each SDK (all empty: the cap on hand-written lines is 0) |
| `surface/` | the language-neutral public surface (`surface.json`) and the evidence it was formed from (`inventory.json`) |

## Gates

| Script | What it fails on |
|---|---|
| `check_generated.py` | a generator failure, committed output that differs from the generator's, a source file the generator did not write, any hand-written line (the cap is 0), a kernel that spells an operation name |
| `check_glue.py` | glue not declared in `glue.json`, a budget overrun, or a banned primitive in schema-derived code |
| `check_template_decisions.py` | a decision (a branch on what Rust should decide) in a runtime template, an emitter string or generated SDK source. Its line rules list spellings; `decision_syntax.py` reads the syntax tree of every template and generated source (tree-sitter, the `dev` extra of `sdks/python`) and finds the same decisions however they are spelled: a default of a member of `api.json`, a fallback, a limit, a length of time, a respelled name, a cache in an instance field |
| `api_lock.py` | an SDK whose public API differs from its lock in `api/` (`--update` refreshes a lock and prints the classification: breaking or additive) |
| `measure.py` | counts each SDK's non-blank, non-comment lines, the unit of the budget `sdks/conformance/check_sdk_size_budget.py` ratchets |

The cross-SDK gates are in `sdks/conformance` and run in CI beside these (`check_source_ownership.py`, `check_wrapper_only.py`,
`check_portable_abi_parity.py`, `check_operation_coverage.py`, `check_sdk_feature_parity.py`, `check_readme_quickstarts.py`).

## Adding or changing an operation

Change the Rust core, then run `generate.py`: the header, the manifest, the description, every SDK and every generated test follow
from it. Every generated test must pass in all six SDKs, and each API lock moves with `api_lock.py --update`. Never fix one SDK by
hand: a fix is either a Rust change or a change to the generator, which then changes all six identically.

## Host callbacks

Every SDK uses the completion ABI only: Rust sends each host request (a tool call, a model call, a storage connector call, a workflow
step, an HTTP server request) through one notifier, and the host answers with `ish_ffi_callback_complete` or `ish_ffi_callback_fail`
(failure report `{type, message, code?, details?}`). Rust abandons a request with the `__ish_cancel` notice and ends a retained session
with a `__ish_*_closed` notice. Each SDK's runtime carries bytes, runs one completion session per call, keeps a retained session alive
until its closed notice and turns its language's cancellation into a native token; it spells no operation name.



## Null and absent members

A response or request member is one of two things, decided once in the Rust schemas and generated the same in every SDK:

- **Required and nullable** (`required` lists it and its type includes `null`): Rust always sends the member, as `null` when it has no
  value. Every generated type keeps it: Python writes it back as `null`, TypeScript keeps `null`, Go uses a pointer without `omitzero`,
  C# sets `JsonIgnoreCondition.Never`, Java uses `Optional` and Rust serde writes `null`.
- **Optional** (not in `required`): Rust omits the member when it has no value, and every SDK reads an absent and a `null` member as
  the same "no value". A schema never needs an observer to tell them apart: a case that must see a value or its absence reads a member
  that is required and nullable (`skills.get` with `record: true` answers `record.directory` as a string or `null`).

A member that carries a JSON value is declared with a JSON type (`{}` for any value), never as a string holding JSON text. The text
members that remain (`payload_text`, `tool_calls_text`, `output_text`, the `request` line of the JSON-RPC and ACP operations,
`config_text`) are text on purpose: the host stores or sends the exact characters, and non-JSON text is valid.

## Required members, named details and printed errors

A type that Rust sends (a response, or a host callback request) has its members required exactly as the Rust schema declares
them, so no SDK makes a caller unwrap a member Rust always sends: `all_optional` (every member optional) applies only to a
type no response or callback request reaches. A type both a request and a response carries is required where Rust always sends
the member (`ToolDescriptor`: `name`, `description`, `parameters`); the schema in `crates/ish-core/schemas` is where that is
decided, and `sdks/conformance/tests/test_required_members.py` pins the audited ones.

An error details member in `error-codes.json` may name an API type with `"x-ish-type": "<Type>"` (a struct type of the API):
the typed details of every SDK then hold that type (`ApprovalRequiredDetails.action` is a `ToolInvocation`, the value
`approved_actions` takes back); a member that is absent or does not fit the type reads as absent.

An error prints as Rust's message in every SDK (`str(error)`, `error.Error()`, `String(error)`, `error.ToString()`,
`String.valueOf(error)`, `error.to_string()`): the case `wire_contract_messages_decode_and_errors_print_identically` compares
the printed text across the six.

A number a host tool receives is written by Rust with the kind its tool's declared parameter schema names (`number` always with
a fraction part, `integer` without), so a host decodes the same kind in every SDK; an untyped Go value is `int64` for an integer
literal and `float64` otherwise, never `uint64`.

A host tool's arguments and a tool call's arguments are one type, plain JSON, in every SDK (`ToolCall.arguments`,
`ToolInvocation.arguments`, the `arguments` of the tool-action operations): a member whose Rust schema keeps `"type": "object"`
for validation says `"x-ish-type": "json"` and the SDKs type it as the untyped JSON value. The value a host sends keeps its kind where its language has two number kinds: a float with no fraction part is written `150.0`
by Python, Java, C# and Rust, so Rust reads a float and hands the host a float. Go and TypeScript cannot: a Go value decoded by
`encoding/json` into an untyped member is a `float64` even for an integer literal (writing it `5.0` would make Rust refuse an
integer member), and JavaScript has one number type, so a whole `float64` or `number` is written as an integer.

A handler returns any value of its language that the SDK's JSON codec writes, including the SDK's own types (a `StreamEvent`, a
`StorageRecord`): Java handlers return `Object`, which Jackson writes through each SDK type's own encoder (every generated record
names it with `@JsonSerialize`), as the Python, TypeScript and Go handlers return `Any`/`unknown`/`any`. `tests/generated_values` of every SDK returns a typed `StreamEvent` and `StorageRecord`
from a tool handler. The Rust SDK's `Error` converts from `serde_json::Error` (`encode_failed` for an I/O category error, else `decode_failed`), so `?` works on
serde_json results.

A guardrail violation's type is `security_policy` (a denied command) or `content_policy` (a blocked keyword), never a host
language's exception name; the printed error is `GuardrailViolationError: <stage>: <type>: <message>` and
`typed_details().message` is the same `<message>`.

An error class's details carry the members the catalogue lists under `required` (error-codes.json) as non-optional: Rust's own
raise sites always send them, so the typed details type has them as plain members, the typed error's constructor takes the details
(a host raising `ApprovalRequiredError` must give its `reason`), and `typed_details()` returns the details or nothing when an error
lacks or mistypes a required member (Python `D | None`, TypeScript `D | undefined`, Go `*D` (nil), C# `D?`, Java `Optional<D>`,
Rust `Option<D>`); a class whose members are all optional returns its details always. Members that only name the Rust path that
raised the error (`kind`, `error_class`, `resolution`, `access`) and members a legitimate raiser omits stay optional: an approval
paused by Rust's gate carries `snapshot_id` and `action`, a host-raised approval only `reason`, and both decode through
`typed_details()` alike (case `host_tool_approval_pauses_the_run_in_every_sdk` checks it in all six SDKs). A class with several codes
requires only the members all of its codes require.

A failed Rust operation served as an agent tool ends the run by the stable code of its error (`permission_denied` or a fatal tool
code), never by words in its text. The text of `skills.read_reference` failures is the bare message
(`Access denied: '<path>' outside skill directory.`, `Skill file '<path>' not found in skill '<name>'.`), the same as
`details.message`; it names no Python exception.
