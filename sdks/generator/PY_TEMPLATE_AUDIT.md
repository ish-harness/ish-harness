# Python template and kernel audit

Every function in `targets/python_templates/runtime.py.tmpl`, `targets/python_templates/agent.py.tmpl` and
`sdks/python/src/ish/_kernel.py`, with its own branch count (`check_wrapper_only.python_ast_branch_count`: nested
functions are counted separately) and its classification:

- **glue**: ctypes, callbacks, async/threading, object lifetimes, reading attributes or calling methods of host Python
  objects, constructing host Python types. Stays in Python.
- **portable**: error classification, config normalisation, defaults, validation, payload shaping, status decisions.
  Belongs in Rust.

"Before" is the state at `09fcefa` (ABI 1.108); "after" is this change (ABI 1.109). A count above 3 needs a branch
budget in `sdks/conformance/wrapper_allowlist.json`; each remaining one carries a one-line reason there.

## What moved to Rust

| Python before (branches) | Portable decision | Rust now |
|---|---|---|
| `_run_error` (23) | agent-run error envelope -> exception class, constructor arguments, attributes, message prefixes, ToolCall validity of an approval action | `agent.host_runner.error` (`ffi/host_runner.rs::classify_error`); Python keeps a class table (`_RUN_ERRORS`, generated from `python_spec/errors.json`) and `cls(*args)` |
| `NativeRunner.__init__` (15) | request shaping: model field, max_turns, artifact barrier defaults, handle fields, draft-model marker, tool list merge, null dropping, timeout validation | `agent.host_runner.prepare` |
| `_rust_model_config` (12) | Rust-run provider vs host-served model; where the timeout override applies | `agent.host_runner.prepare` (`resolve_host_model_config`) |
| `_model_options` (2) | options only for a host model provider | `agent.host_runner.prepare` |
| `_tool_descriptor` (8), `_tool_schema` (6) | descriptor defaults (`unnamed_tool`, `""`), schema selection (OpenAI form wins, else parameters schema), optional-field filtering, `staged` | `agent.host_runner.prepare` (`host_tool_descriptor`) |
| `NativeRunner._payload` (10) | duplicate `checkpoint_run_id is required ...` check | already in Rust (`runner.checkpoint.validate_controls`); the Python copy is gone, optional fields go through `_drop` |
| `_model_response` (9) | ModelResponse defaults: tool-call `id` "tc_0", `name` "", `arguments` {}; null/empty usage fields omitted | `normalize_host_model_response` (ffi.rs) now treats null/"" as absent and fills tool-call defaults |
| `_unmask_nested` (7), `_unmask_nested.sanitize` (8) | which unmasked strings a custom policy must sanitize (`[SECRET:` marker / skip-plain rule, shape following) and dropping the Rust policy | `security.masker.unmask_nested_host` returns `host_sanitize_paths`; Python only calls `policy.sanitize` per path |
| `_call` (4) | error `code` -> exception class | table `_ERROR_CODES` generated from `python_spec/errors.json` (2 branches left: try/except and the no-mapping re-raise) |
| 6 copies of `guarded.call` (4 each) in spec bodies | none (glue) | deduplicated into one `_host_step` in `runtime.py.tmpl` |

## Function list (after)

### runtime.py.tmpl

| Function | Branches | Class | Note |
|---|---|---|---|
| `_drop` | 2 | glue | unset optional fields are not sent |
| `_num` | 3 | glue | NaN/inf as text so Rust's validation rejects them |
| `_call` | 2 | glue | IshError -> mapped class via `_ERROR_CODES` |
| `_host_step` / `.call` | 0 / 4 | glue | workflow/step callback as completion handler |
| `ish_invoke_json_py` | 0 | glue | raw envelope |
| `_getter.*` | 0 | glue | PyO3-shaped descriptor |
| `_Handle.__del__` | 3 | glue | handle lifetime |

### agent.py.tmpl

| Function | Branches | Class | Note |
|---|---|---|---|
| `NativeCancellationToken.*` | 0 | glue | native token lifetime |
| `NativeRegisterScopes.*` | 0-1 | glue | live Python dict snapshots under a lock |
| `prepare_runner_trace_context_py` | 1 | glue (+1 portable check) | `isinstance(raw, dict)` guard before JSON; parsing is `trace.context.parse_headers` |
| `runner_cache_identity_py` | 2 | glue | canonical JSON text of a host value (not moved: see below) |
| `runner_checkpoint_execution_fingerprint_py` | 4 | glue | calls the model object's config getter; fingerprint is `runner.checkpoint.fingerprint` (public function, no private budget) |
| `_split_opaque` | 6 | glue | holds back non-JSON host objects; budget kept |
| `_wire_path`, `_restore_opaque` | 1, 3 | glue | path marshalling |
| `sanitize_nested_data_plane_py`, `find_forged_secret_path_py` | 2, 2 | glue | marshal + op |
| `_custom_sanitizer` | 2 | glue | probes a host policy object for a custom engine |
| `_tool_backend_fields` | 2 | glue | reads a tool backend object |
| `_at` | 0 | glue | value at a path |
| `_unmask_nested` | 1 | glue | marshal, op, apply host sanitizer at Rust-named paths |
| `_plain` | 7 | glue | Python value kinds -> JSON; budget kept |
| `_message` | 3 | glue | message object -> JSON |
| `_fields`, `_model_response` | 1, 1 | glue | read attributes; Rust fills defaults |
| `_fatal` | 1 | glue | failure text protocol (`FatalPythonError::`, `ApprovalRequired::`) |
| `_captured_loop`, `_awaited`, `_await_value` | 3, 0, 6 | glue | event loops; `_await_value` budget kept |
| `_guarded` / `.handler` | 0 / 4 | glue | callback failure text; budget kept |
| `_object`, `_data` | 1, 1 | glue | which host values cross as data |
| `_model_config` | 3 | glue | call the model object's config getter |
| `_model_handler` / `.generate` | 0 / 9 | glue | which model protocol the host object implements; budget kept |
| `_attr`, `_openai_tool`, `_tool_record` | 2, 3, 1 | glue | read tool object attributes/methods |
| `_tool_text`, `_tool_handler.invoke` | 1, 3 | glue | call host tool, enforce str result |
| `_StagedTools.__call__` | 9 | glue | dispatch Rust-named stage to Python hooks, invocation state; budget kept |
| `_uses_stages` | 3 | glue | probe |
| `_json_result_handler.handle` | 2 | glue | policy/lifecycle callback |
| `_approval_required`, `_host_class`, `_run_error` | 0, 1, 2 | glue | construct the class Rust named |
| `_loop_running_here`, `_loop_sync_allowed` | 2, 5 | glue | asyncio deadlock avoidance; `_loop_sync_allowed` budget (was inside `__init__`) |
| `_tool_tables` | 2 | glue | Python dispatch tables by Rust-returned names |
| `_approved_actions`, `_trace_context` | 3, 2 | glue | contextvar read; JSON text parse with the historical message |
| `NativeRunner._cache_size`, `._cached` | 0, 4 | glue | object-identity cache; budget kept |
| `NativeRunner.__init__` | 2 | glue | read objects, one op call |
| `NativeRunner._inside_tool_callback`, `._handlers` | 2, 2 | glue | contextvar; handler table and mask |
| `NativeRunner._payload` | 2 | glue | merge per-run fields |
| `NativeRunner._execute` | 5 | glue | thread check, token lifetime, entry point, envelope; budget kept |
| `NativeRunner.run_sync`, `.stream_sync` | 1, 2 | glue | marshal |

### _kernel.py (unchanged)

All glue: library loading (`_library_path` 3, `lib` 3), byte bridge (`_take` 2, `_text` 1, `unwrap` 1), `Token.*` (0-2),
`_Session.*` (0-3), `_private_loop` 0, `_notify` 5 (budget kept), `request_id`/`chunk` 0, `_on_event` 4 (budget kept),
`_invoke` 1, `run` 4, `arun` 3, `arun.work` 3, `retain` 3.

## Not moved, and why

- `_split_opaque`, `_plain`, `_message`, `_fields`: Rust cannot see Python object kinds or identities.
- `_model_handler.generate`, `_StagedTools.__call__`, `_tool_handler`, `_json_result_handler`, `_guarded`,
  `_host_step`, `from_connector.storage`, `NativeWorkflowPersistenceAdapter.__init__.store`: callback dispatch to host
  objects. `store` still maps an `AttributeError` on `claim_workflow_step` to the documented `TypeError`; that is a
  statement about the host object, kept in Python.
- `_loop_sync_allowed`, `_execute`, `_await_value`, `_captured_loop`: asyncio/threading.
- `runner_cache_identity_py`: canonical JSON of host values for a Python-side object cache key; the identity is only
  used by the Python runner cache.
- `prepare_runner_trace_context_py`'s `isinstance(raw, dict)` guard (one branch): a non-dict cannot always be
  serialised to JSON, so the check happens before marshalling.
- Spec bodies (`python_spec/*.json`) are outside the template budget; `execute_transactional_side_effect_sync`
  still normalises `capability_tier` and three `eval.*` bodies map `invalid_argument` by hand. Not touched here.
