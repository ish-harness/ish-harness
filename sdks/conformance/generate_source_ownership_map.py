#!/usr/bin/env python3
"""Generate explicit declaration-to-bridge-to-Rust source records.

The output is a reviewable ledger derived from the public API inventory. It is
evidence of intended ownership and source locations, not a language-aware call
graph proof.
"""

from __future__ import annotations

import importlib.util
import hashlib
import json
import re
from pathlib import Path

PYTHON_AUDIT = Path("/tmp/python-callpath-audit.json")
GO_TS_AUDIT = Path("/tmp/go-ts-callpath-audit.json")

ROOT = Path(__file__).resolve().parents[2]
CHECKER = Path(__file__).with_name("check_source_ownership.py")
OUTPUT = Path(__file__).with_name("source-ownership-map.json")


def main() -> int:
    spec = importlib.util.spec_from_file_location("ownership_checker", CHECKER)
    assert spec and spec.loader
    checker = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(checker)

    inventory = json.loads(checker.INVENTORY.read_text())
    capabilities = json.loads(checker.CAPABILITIES.read_text())
    operations = set(json.loads(checker.MANIFEST.read_text())["operations"])
    feature_ids = {
        feature["id"] for feature in capabilities.get("feature_inventory", [])
    }
    api_items = {item["id"]: item for item in inventory.get("api_items", [])}
    # Keep already reviewed source evidence as the authoritative starting
    # point. The /tmp audit exports are useful for bootstrapping new records,
    # but they can be older than the source and must never silently replace a
    # stronger checked-in record during regeneration. The checker below will
    # reject preserved evidence when its body/signature no longer matches.
    existing_records = {}
    if OUTPUT.is_file():
        existing_records = {
            row.get("id"): row
            for row in json.loads(OUTPUT.read_text()).get("call_paths", [])
            if isinstance(row, dict) and isinstance(row.get("id"), str)
        }
    # A signature change gives a declaration a new stable ID; find its record by public path then (only when that path
    # names one record of that kind). The checker still re-verifies the carried evidence against the current body.
    existing_by_path: dict[tuple, list[dict]] = {}
    for row in existing_records.values():
        existing_by_path.setdefault((row.get("sdk"), row.get("public_path"), row.get("declaration_kind")), []).append(row)

    def completion_bindings(public_path: str) -> list[dict]:
        """Generated completion adapters of a public path (verified by the checker)."""
        return [
            {
                "source": checker.PYTHON_GENERATED_CORE,
                "symbol": symbol,
                **({"helpers": helpers} if helpers else {}),
                "entry_points": [entry],
            }
            for symbol, helpers, entry in checker.PYTHON_COMPLETION_PATHS[public_path]["bindings"]
        ]

    def refresh_go_ts_bodies(item: dict, evidence: dict) -> dict:
        """Refresh recorded method excerpts from the current exact declaration bodies."""
        refreshed = dict(evidence)
        body_rows = []
        for row in evidence.get("method_body_evidence", []):
            source = row.get("source")
            if not isinstance(source, str) or not (ROOT / source).is_file():
                body_rows.append(row)
                continue
            path = ROOT / source
            if item.get("sdk") == "go":
                source_text = path.read_text(errors="ignore")
                current_body = checker.named_brace_body(
                    source_text, row.get("signature", "")
                )
                matches = [current_body] if current_body is not None else []
                # A signature can change while the declaration remains the
                # same public callable. Refresh from the unique current Go
                # method rather than retaining an obsolete audit excerpt.
                if not matches:
                    candidates = [
                        (name, body, owner)
                        for name, body, owner in checker.go_callable_bodies(path)
                        if name == item.get("name")
                        and (owner == item.get("type"))
                    ]
                    if len(candidates) == 1:
                        current_body = candidates[0][1]
                        matches = [current_body]
                        body_offset = source_text.find(current_body)
                        function_start = source_text.rfind("\nfunc ", 0, body_offset)
                        if function_start < 0 and source_text.startswith("func "):
                            function_start = 0
                        opening = source_text.find("{", body_offset)
                        if function_start >= 0 and opening >= 0:
                            row["signature"] = source_text[function_start:opening].strip()
            else:
                method_name = "constructor" if item.get("name") == "<call-signature>" else item.get("name", "")
                declarations = checker.typescript_callable_bodies(str(path)).get(method_name, [])
                owned_declarations = [
                    body for signature, body, owner in declarations
                    if owner == item.get("type")
                ]
                matches = [
                    body for signature, body, owner in declarations
                    if row.get("signature") in signature and owner == item.get("type")
                ]
                if len(matches) != 1 and len(owned_declarations) == 1:
                    matches = owned_declarations
                if len(matches) == 1:
                    row["signature"] = next(
                        signature for signature, body, owner in declarations
                        if body == matches[0] and owner == item.get("type")
                    )
            if len(matches) == 1:
                body = matches[0]
                refreshed_row = dict(row)
                refreshed_row["body_excerpt"] = body
                refreshed_row["body_sha256"] = hashlib.sha256(body.encode("utf-8")).hexdigest()
                body_rows.append(refreshed_row)
            else:
                body_rows.append(row)
        refreshed["method_body_evidence"] = body_rows
        refreshed["method_body_evidence"] = body_rows
        return refreshed
    all_sources = {
        sdk: checker.source_files(ROOT / "sdks" / sdk)
        for sdk in ("python", "typescript")  # go, csharp and java are generated (sdks/generator): no hand-written call paths
    }
    python_evidence = {}
    if PYTHON_AUDIT.is_file():
        for row in json.loads(PYTHON_AUDIT.read_text()).get("evidence_records", []):
            evidence = row.get("evidence")
            if row.get("id"):
                python_evidence["id:" + row["id"]] = evidence
            if row.get("public_path"):
                python_evidence["path:" + row["public_path"]] = evidence
    go_ts_evidence = {}
    if GO_TS_AUDIT.is_file():
        go_ts_evidence = {
            (row.get("sdk"), row.get("public_path")): row
            for row in json.loads(GO_TS_AUDIT.read_text()).get("rows", [])
        }
    rows = []
    for item in checker.callable_rows(inventory):
        sdk = item["sdk"]
        mapping = item.get("mapping") or {}
        cap = mapping.get("rust_capability")
        sdk_paths = checker.sdk_sources(item, all_sources)
        rust_paths = [
            path for path in checker.rust_sources(item, capabilities, operations)
            if path.suffix == ".rs"
        ]
        bridge_source = checker.BRIDGES[sdk][0]
        item_kind = api_items.get(item["id"], {}).get("kind")
        capability_kind = (
            "abi_operation" if cap in operations
            else "capability_family" if cap in feature_ids
            else "unknown"
        )
        # Workflow builder methods only assemble a declarative JSON spec. Rust
        # validates and executes it later in Validate/Run; mapping every setter
        # to workflow.graph.validate hid that distinction.
        path = item.get("public_path", "")
        staged_workflow_methods = {
            "ish.DurableWorkflow.Entry", "ish.DurableWorkflow.AddStep",
            "ish.DurableWorkflow.AddStepWithOptions", "ish.DurableWorkflow.AddNode",
            "ish.DurableWorkflow.AddNodeWithOptions", "ish.DurableWorkflow.AddJoinStep",
            "ish.DurableWorkflow.AddJoinNode", "ish.DurableWorkflow.AddMapStep",
            "ish.DurableWorkflow.AddMapNode", "ish.DurableWorkflow.AddEdge",
            "ish.DurableWorkflow.AddParallel", "ish.DurableWorkflow.AddParallelEdges",
            "ish.DurableWorkflow.AddConditional", "ish.DurableWorkflow.AddConditionalEdges",
            "ish.DurableWorkflow.SetReducer", "ish.DurableWorkflow.MaxSteps",
            "ish.DurableWorkflow.WithMaxSteps", "ish.DurableWorkflow.CompensateOnFailure",
            "ish.DurableWorkflow.entry", "ish.DurableWorkflow.addStep",
            "ish.DurableWorkflow.addStepWithOptions", "ish.DurableWorkflow.addNode",
            "ish.DurableWorkflow.addNodeWithOptions", "ish.DurableWorkflow.addJoinStep",
            "ish.DurableWorkflow.addJoinNode", "ish.DurableWorkflow.addMapStep",
            "ish.DurableWorkflow.addMapNode", "ish.DurableWorkflow.addEdge",
            "ish.DurableWorkflow.addParallel", "ish.DurableWorkflow.addParallelEdges",
            "ish.DurableWorkflow.addConditional", "ish.DurableWorkflow.addConditionalEdges",
            "ish.DurableWorkflow.setReducer", "ish.DurableWorkflow.maxSteps",
            "ish.DurableWorkflow.withMaxSteps", "ish.DurableWorkflow.compensateOnFailure",
        }
        if sdk in {"go", "typescript"}:
            sdk_text = "\n".join(
                (ROOT / raw).read_text(errors="ignore")
                for raw in sorted(source.relative_to(ROOT).as_posix() for source in sdk_paths)
            )
            if path in staged_workflow_methods:
                invocation_kind = "staged_dto"
                invocation_note = "Local declarative spec assembly; Rust is reached by workflow Validate/Run."
            elif cap in operations and f'"{cap}"' in sdk_text:
                invocation_kind = "operation_reference_in_sdk_source"
                invocation_note = "Operation literal occurs in a listed SDK source file; this is not method-body proof."
            else:
                invocation_kind = "indirect_or_unverified"
                invocation_note = "No direct operation literal in listed source; delegated, callback, or family mapping needs body-level trace."
        else:
            invocation_kind = "not_audited_in_this_pass"
            invocation_note = "Method-body invocation mode not reviewed in the Go/TypeScript pass."
        row = {
            "id": item["id"],
            "sdk": sdk,
            "public_path": item.get("public_path"),
            "sdk_sources": sorted(path.relative_to(ROOT).as_posix() for path in sdk_paths),
            "bridge_source": bridge_source,
            "rust_capability": cap,
            "rust_capability_kind": capability_kind,
            "declaration_kind": item_kind,
            "invocation_kind": invocation_kind,
            "invocation_note": invocation_note,
            "rust_sources": sorted(path.relative_to(ROOT).as_posix() for path in rust_paths),
            "evidence_kind": "audited_declaration_to_implementation_path",
        }
        if sdk == "python":
            evidence = python_evidence.get(
                "path:" + item.get("public_path", ""),
                python_evidence.get("id:" + item["id"]),
            )
            # Older audit exports can omit simple context/memory methods even
            # though the current callable and its local delegates visibly reach
            # the mapped Rust ABI operation. Record that source evidence from
            # the checked-in implementation instead of preserving a null row.
            if (
                (not isinstance(evidence, dict)
                 or not isinstance(evidence.get("evidence"), dict)
                 or not isinstance(evidence["evidence"].get("kind"), str))
                and cap in operations
            ):
                for source_path in sdk_paths:
                    source_texts = [
                        (ROOT / source_path).read_text(errors="ignore")
                    ]
                    # ProgressiveContext delegates through the common Context
                    # facade in the adjacent module.
                    if item.get("module") == "ish.context.document":
                        context_facade = ROOT / "sdks/python/src/ish/context/__init__.py"
                        if context_facade.is_file():
                            source_texts.append(context_facade.read_text(errors="ignore"))
                    callable_row = checker.python_inherited_named_callable(
                        source_texts,
                        item.get("name", ""),
                        item.get("name", ""),
                        item.get("type"),
                    )
                    if callable_row is None:
                        continue
                    if cap in callable_row[0] or checker.python_operation_reachable(
                        source_texts,
                        item.get("name", ""),
                        item.get("type"),
                        cap,
                    ):
                        evidence = {
                            "kind": "direct_abi_operation",
                            "source": source_path.relative_to(ROOT).as_posix(),
                            "operation": cap,
                            "symbol": item.get("name"),
                        }
                        break
            # A generated facade method (sdks/c/abi/facades.json callback_methods / graph) runs a C ABI entry
            # point that takes host callbacks through the facade's _run_entry helper; record that entry point.
            if not isinstance(evidence, dict) and item.get("module") == "ish.facades":
                for source_path in sdk_paths:
                    callable_row = checker.python_named_callable(
                        [(ROOT / source_path).read_text(errors="ignore")],
                        item.get("name", ""), item.get("name", ""), item.get("type"),
                    )
                    entry = re.search(r"\b_run_entry(?:\(|_blocking\(\s*'[\w.]+',)\s*'(ish_ffi_\w+)'", callable_row[0]) if callable_row else None
                    if entry:
                        evidence = {
                            "kind": "facade_c_abi_entrypoint",
                            "source": source_path.relative_to(ROOT).as_posix(),
                            "symbol": f"{item.get('type')}.{item.get('name')}",
                            "entry_point": entry.group(1),
                            "trace": "The generated facade method runs this C ABI entry point; Rust owns the run and calls back only the host callbacks the method passes.",
                        }
                        break
            # A generated typed request/response (ish/dto.py) is built by the one _Dto.__init__ it
            # inherits; the class names the Rust operation whose schema it carries.
            if not isinstance(evidence, dict) and item.get("module") == "ish.dto" and item.get("name") == "__init__":
                evidence = {
                    "kind": "python_inherited_method",
                    "source": "sdks/python/src/ish/dto.py",
                    "symbol": "_Dto",
                    "operation": cap,
                    "trace": (
                        f"{item.get('type')} inherits _Dto.__init__, which stores the fields as the JSON "
                        f"object of Rust {cap}'s schema; Rust validates it when the operation runs."
                    ),
                }
            # A generated typed value's alternate constructor (a classmethod whose whole body is `return cls(...)`, as
            # ModelConfig.from_name) builds the value through the same inherited _Dto.__init__.
            if not isinstance(evidence, dict) and item.get("module") == "ish.dto" and item.get("type"):
                body = re.search(
                    rf"class {re.escape(item['type'])}\(_Dto\):.*?@classmethod\n    def {re.escape(item['name'])}\(cls\b[^\n]*\n"
                    rf"(?:        \"\"\"[^\n]*\"\"\"\n)?        return cls\([^\n]*\)\n(?!        \S)",
                    (ROOT / "sdks/python/src/ish/dto.py").read_text(), re.S)
                if body and "\nclass " not in body.group(0)[1:]:
                    evidence = {
                        "kind": "python_inherited_method",
                        "source": "sdks/python/src/ish/dto.py",
                        "symbol": "_Dto",
                        "operation": cap,
                        "trace": (
                            f"{item.get('type')}.{item['name']} returns cls(...), built by the _Dto.__init__ it inherits, "
                            f"which stores the fields as the JSON object of Rust {cap}'s schema; Rust validates it when the operation runs."
                        ),
                    }
            # The import-time API inventory represents inherited Context
            # methods as ProgressiveContext declarations. Preserve that exact
            # inheritance path instead of emitting an unresolved null row.
            inherited_context_ops = {
                "ish.context.document.ProgressiveContext.__init__": ("__init__", "context.create"),
                "ish.context.document.ProgressiveContext.clear": ("clear", "context.clear"),
                "ish.context.document.ProgressiveContext.get": ("get", "context.get"),
                "ish.context.document.ProgressiveContext.list_entries": ("list_entries", "context.list"),
                "ish.context.document.ProgressiveContext.set": ("set", "context.set"),
            }
            if not isinstance(evidence, dict) and path in inherited_context_ops:
                inherited_symbol, inherited_operation = inherited_context_ops[path]
                evidence = {
                    "kind": "python_inherited_method",
                    "source": "sdks/python/src/ish/context/__init__.py",
                    "symbol": inherited_symbol,
                    "operation": inherited_operation,
                    "trace": (
                        f"ProgressiveContext inherits Context.{inherited_symbol}; "
                        f"Context.{inherited_symbol} delegates to {inherited_operation}."
                    ),
                }
            if (
                not isinstance(evidence, dict)
                and path == "ish.context.document.ProgressiveContext.get_tools"
            ):
                evidence = {
                    "kind": "python_inherited_method",
                    "source": "sdks/python/src/ish/context/__init__.py",
                    "symbol": "get_tools",
                    "operation": "context.agent_tools",
                    "trace": (
                        "ProgressiveContext.get_tools delegates with super() to "
                        "Context.get_tools, which calls Rust context.agent_tools."
                    ),
                }
            if path == "ish.prompts.assemble_system_prompt":
                evidence = {
                    "kind": "direct_abi_operation",
                    "source": "sdks/python/src/ish/prompts.py",
                    "symbol": "assemble_system_prompt",
                    "operation": "prompt.assemble",
                    "line": 36,
                    "trace": "Python serializes the request and delegates prompt composition to Rust prompt.assemble.",
                }
            if path == "ish.model_supports_temperature":
                evidence = {
                    "kind": "direct_abi_operation",
                    "source": "sdks/python/src/ish/__init__.py",
                    "symbol": "model_supports_temperature",
                    "operation": "model.supports_temperature",
                    "trace": "Python delegates model capability detection to the shared Rust model.supports_temperature operation.",
                }
            # Python reaches Rust only through the C ABI: each native symbol the
            # hand-written layer calls is defined in the generated
            # `_ish_core.py`, which names its ABI operation(s) through `Op`.
            # check_source_ownership.py re-verifies the Python call, the exact
            # generated definition and the recorded operations.
            def c_abi_function(source, symbol, generated, former=None, path_hops=()):
                binding = checker.generated_c_abi_binding_record(generated)
                record = {
                    "kind": "python_c_abi_function",
                    "source": source,
                    "symbol": symbol,
                    "path": [path, *path_hops],
                    "native_call": f"_ish_core.{generated}",
                }
                if former:
                    record["former_rust_core_calls"] = former
                record["binding"] = binding
                record["trace"] = (
                    f"{path} calls the generated _ish_core.{generated}, which marshals to the C ABI "
                    + (", ".join(binding.get("operations") or binding.get("entry_points") or []) or "generic invoke")
                    + "; the Rust implementation behind the ABI is proven by the ABI gates."
                )
                return record

            def c_abi_method(source, symbol, native_call, generated, former=None):
                binding = checker.generated_c_abi_binding_record(generated)
                record = {
                    "kind": "python_c_abi_method",
                    "source": source,
                    "symbol": symbol,
                    "native_call": native_call,
                }
                if former:
                    record["former_rust_core_calls"] = former
                record["binding"] = binding
                record["trace"] = (
                    f"{symbol} reaches the generated _ish_core {generated}, which marshals to the C ABI "
                    + ", ".join(binding.get("operations") or binding.get("entry_points") or [])
                    + "; the Rust implementation behind the ABI is proven by the ABI gates."
                )
                return record

            c_abi_functions = {
                "ish.primitives.base.minify_json_schema": (
                    "sdks/python/src/ish/primitives/base.py", "minify_json_schema", "minify_json_schema_py", ["minify_json_schema"],
                ),
                "ish.integrations.persistence.verify_environment_integrity": (
                    "sdks/python/src/ish/integrations/persistence.py", "verify_environment_integrity", "verify_env_integrity_py", ["verify_environment_integrity"],
                ),
                "ish.primitives.types.parse_traceparent": (
                    "sdks/python/src/ish/primitives/types.py", "parse_traceparent", "parse_traceparent_py", None,
                ),
                "ish.primitives.types.format_traceparent": (
                    "sdks/python/src/ish/primitives/types.py", "format_traceparent", "format_traceparent_py", None,
                ),
                "ish.primitives.types.parse_trace_context": (
                    "sdks/python/src/ish/primitives/types.py", "parse_trace_context", "parse_trace_context_py", None,
                ),
                "ish.primitives.types.derive_child_trace_context": (
                    "sdks/python/src/ish/primitives/types.py", "derive_child_trace_context", "derive_child_trace_context_py", None,
                ),
                "ish.evaluation.aggregate_eval_artifact_by_tag": (
                    "sdks/python/src/ish/evaluation.py", "aggregate_eval_artifact_by_tag", "aggregate_eval_artifact_by_tag_direct", ["aggregate_eval_artifact_by_tag"],
                ),
                "ish.integrations.sandbox.run_wasi_module": (
                    "sdks/python/src/ish/integrations/sandbox.py", "run_wasi_module", "run_wasi_module_py", ["ish_invoke_json"],
                ),
                # IshClient.invoke passes the caller's operation to the generic invoke; call_with_handlers runs
                # ish_ffi_call_with_completion_handlers with the caller's operation and handler table.
                "ish.functions.abi_invoke": (
                    "sdks/python/src/ish/functions.py", "abi_invoke", "_call", None,
                ),
                "ish.client.IshClient.invoke": (
                    "sdks/python/src/ish/client.py", "IshClient.invoke", "_call", None,
                ),
                "ish.client.IshClient.invoke_async": (
                    "sdks/python/src/ish/client.py", "IshClient.invoke_async", "_call", None,
                ),
                "ish.client.IshClient.call_with_handlers": (
                    "sdks/python/src/ish/client.py", "IshClient.call_with_handlers", "_call_with_handlers_blocking", None,
                ),
                "ish.client.IshClient.call_with_handlers_async": (
                    "sdks/python/src/ish/client.py", "IshClient.call_with_handlers_async", "_call_with_handlers", None,
                ),
            }
            if path in c_abi_functions:
                evidence = c_abi_function(*c_abi_functions[path])
            # Constructors and methods backed by generated native classes need
            # evidence on both sides: the Python wrapper's exact native call and
            # the generated class method's C ABI operation.
            c_abi_methods = {
                "ish.primitives.interceptors.MetricsInterceptor.on_lifecycle": (
                    "sdks/python/src/ish/primitives/interceptors.py", "MetricsInterceptor.on_lifecycle",
                    "self._native.on_lifecycle_json", "NativeMetrics.on_lifecycle_json", ["self.inner.on_lifecycle"],
                ),
                "ish.events.BoundedMailbox.send": (
                    "sdks/python/src/ish/events/__init__.py", "BoundedMailbox.send",
                    "self._native.send", "NativeBoundedMailbox.send", ["self.inner.send"],
                ),
                "ish.events.DurableMailbox.send": (
                    "sdks/python/src/ish/events/__init__.py", "DurableMailbox.send",
                    "self._native.send", "NativeDurableMailbox.send", None,
                ),
                "ish.events.DurableMailbox.pop": (
                    "sdks/python/src/ish/events/__init__.py", "DurableMailbox.pop",
                    "self._native.pop", "NativeDurableMailbox.pop", None,
                ),
                "ish.events.DurableMailbox.is_empty": (
                    "sdks/python/src/ish/events/__init__.py", "DurableMailbox.is_empty",
                    "self._native.is_empty", "NativeDurableMailbox.is_empty", None,
                ),
                "ish.events.DurableMailbox.stats": (
                    "sdks/python/src/ish/events/__init__.py", "DurableMailbox.stats",
                    "self._native.stats", "NativeDurableMailbox.stats", None,
                ),
                "ish.context.BlobTable.__init__": (
                    "sdks/python/src/ish/context/__init__.py", "BlobTable.__init__",
                    "_ish_core.NativeBlobTable", "NativeBlobTable.__init__", ["CoreBlobTable::new", "CoreBlobTable::with_cache_capacity"],
                ),
                "ish.context.BlobTable.store": (
                    "sdks/python/src/ish/context/__init__.py", "BlobTable.store",
                    "self._native.store", "NativeBlobTable.store", ["self.inner.store_with_metadata"],
                ),
                "ish.primitives.permissions.SecretMasker.__init__": (
                    "sdks/python/src/ish/primitives/permissions.py", "SecretMasker.__init__",
                    "_ish_core.NativeSecretMasker", "NativeSecretMasker.__init__", ["CoreSecretMasker::new"],
                ),
                # The sandboxes release their Rust sandbox through the generated _Handle.close, whose
                # NativeSandbox._CLOSE names the handle.close operation.
                **{
                    f"ish.integrations.sandbox.{kind}.close": (
                        "sdks/python/src/ish/integrations/sandbox.py", "LocalSandbox.close",
                        "self._native.close", "NativeSandbox.close", None,
                    )
                    for kind in ("LocalSandbox", "ProcessSandbox", "KernelSandbox")
                },
                "ish.memory.AgentsMdMemory.__init__": (
                    "sdks/python/src/ish/memory/__init__.py", "AgentsMdMemory.__init__",
                    "_ish_core.NativeAgentsMdMemory", "NativeAgentsMdMemory.__init__", ["CoreAgentsMdMemory::from_paths"],
                ),
            }
            if path in c_abi_methods:
                evidence = c_abi_method(*c_abi_methods[path])
            # IshClient.open_storage_connector / open_workflow_step_store run one persistence helper, which opens
            # the Rust persistence handle through a generated native class (its C ABI entry point or operation).
            client_persistence = {
                "ish.client.IshClient.open_storage_connector": (
                    "_open_storage_connector", "_ish_core.NativeSqliteWalLogger.from_connector", "NativeSqliteWalLogger.from_connector",
                ),
                "ish.client.IshClient.open_workflow_step_store": (
                    "_open_workflow_step_store", "_ish_core.NativeWorkflowPersistenceAdapter", "NativeWorkflowPersistenceAdapter.__init__",
                ),
            }
            if path in client_persistence:
                helper, native_call, generated = client_persistence[path]
                evidence = {
                    **c_abi_method("sdks/python/src/ish/integrations/persistence.py", f"IshClient.{item.get('name')}", native_call, generated),
                    "path": [path, helper],
                }
            if path == "ish.primitives.workflows.DurableWorkflow.__init__":
                evidence = {
                    "kind": "resource_lifecycle_glue",
                    "source": "sdks/python/src/ish/primitives/workflows.py",
                    "symbol": "DurableWorkflow.__init__",
                    "trace": "The constructor only assembles host callback references and a declarative workflow spec; Rust executes the sequence/graph and requests callbacks through the generated C ABI completion adapter.",
                }
            # Agent call forms (and the IshClient forms that run them through AgentRequest._run): the Runner method
            # and generated NativeRunner method check_source_ownership re-derives from the current source.
            agent_chain = (
                checker.python_agent_form_chain(item.get("name", ""))
                if item.get("type") in {"Agent", "IshClient"} and cap == "agent.run" else None
            )
            if agent_chain and not checker.verify_python_agent_form(
                path, item, {"runner_method": agent_chain[0], "native_method": agent_chain[1]}, operations
            ):
                evidence = {
                    "kind": "python_agent_form",
                    "source": "sdks/python/src/ish/primitives/agent.py",
                    "symbol": f"{item.get('type')}.{item.get('name')}",
                    "runner_method": agent_chain[0],
                    "native_method": agent_chain[1],
                    "trace": (
                        f"{item.get('type')}.{item.get('name')} runs Agent.{item.get('name')}, which runs Runner.{agent_chain[0]}; "
                        f"it runs NativeRunner.{agent_chain[1]} on the NativeRunner Runner._prepare_run builds, which runs the "
                        "C ABI completion entry point ish_ffi_agent_run_completion_v2, whose Rust chain reaches CoreRunner."
                    ),
                }
            entry = checker.python_completion_entry_call(item) if item.get("type") == "IshClient" else None
            if entry:
                evidence = {
                    "kind": "python_completion_entry_call",
                    "source": "sdks/python/src/ish/client.py",
                    "symbol": f"IshClient.{item.get('name')}",
                    "entry_point": entry,
                    "trace": f"Runs the C ABI completion entry point {entry} through the generated _ish_core run-entry helper; Rust owns the run and calls back only the handlers given.",
                }
            row["call_evidence"] = {
                "kind": "python_source_audit",
                "evidence": evidence,
            }
            row["invocation_kind"] = (
                (evidence or {}).get("kind")
                if isinstance(evidence, dict)
                else "unresolved"
            )
            row["invocation_note"] = "Method-level path was captured by the Python source audit."
        elif sdk in {"go", "typescript"}:
            evidence = go_ts_evidence.get((sdk, item.get("public_path")), {})
            method_bodies = []
            for body in evidence.get("method_body_evidence", []):
                raw_source = body.get("source", "")
                try:
                    raw_source = Path(raw_source).resolve().relative_to(ROOT).as_posix()
                except (ValueError, OSError):
                    pass
                method_bodies.append({
                    "source": raw_source,
                    "signature": body.get("signature"),
                    "body_excerpt": body.get("body"),
                    "body_sha256": body.get("body_sha256"),
                })
            # Old audit exports sometimes omit ordinary constructors/getters.
            # Recover a body only when the current source has one unique method
            # with the inventoried name and owner.
            if not method_bodies:
                lookup_name = "constructor" if item.get("name") == "<call-signature>" else item.get("name")
                candidate_paths = list(sdk_paths)
                if sdk == "go":
                    candidate_paths.extend(p for p in checker.source_files(ROOT / "sdks/go") if p not in candidate_paths)
                for source_path in candidate_paths:
                    if sdk == "typescript":
                        candidates = [
                            (header, body, owner)
                            for header, body, owner in checker.typescript_callable_bodies(str(source_path)).get(lookup_name or "", [])
                            if owner == item.get("type")
                        ]
                        if len(candidates) == 1:
                            header, body, _owner = candidates[0]
                            method_bodies.append({
                                "source": source_path.relative_to(ROOT).as_posix(),
                                "signature": header,
                                "body_excerpt": body,
                                "body_sha256": hashlib.sha256(body.encode("utf-8")).hexdigest(),
                            })
                            break
                    elif sdk == "go":
                        candidates = [
                            (body, owner)
                            for name, body, owner in checker.go_callable_bodies(source_path)
                            if name == lookup_name and (owner == item.get("type"))
                        ]
                        if len(candidates) == 1:
                            body, _owner = candidates[0]
                            source_text = source_path.read_text(errors="ignore")
                            offset = source_text.find(body)
                            function_start = source_text.rfind("\nfunc ", 0, offset)
                            if function_start < 0 and source_text.startswith("func "):
                                function_start = 0
                            opening = source_text.find("{", offset)
                            if function_start >= 0 and opening >= 0:
                                header = source_text[function_start:opening].strip()
                                method_bodies.append({
                                    "source": source_path.relative_to(ROOT).as_posix(),
                                    "signature": header,
                                    "body_excerpt": body,
                                    "body_sha256": hashlib.sha256(body.encode("utf-8")).hexdigest(),
                                })
                                break
            detail = evidence.get("invocation_evidence", {})
            actual_operations = evidence.get("actual_operations", [])
            # Prefer exact current callable bodies to an older generated audit
            # summary when those bodies directly name the mapped ABI operation.
            # Never infer a call from unrelated text elsewhere in an SDK file.
            current_direct_operations = {
                operation
                for method in method_bodies
                for operation in operations
                if operation in (method.get("body_excerpt") or "")
            }
            if cap in operations and cap in current_direct_operations:
                actual_operations = sorted(current_direct_operations)
                detail = {**detail, "kind": "direct_operation_call"}
            elif (
                cap == "workflow.graph.validate"
                and item.get("type") == "DurableWorkflow"
                and (item.get("name") or "").lower() not in {"validate", "run"}
            ):
                detail = {**detail, "kind": "staged_dto"}
                evidence = {**evidence, "mapping_assessment": "staged_or_host_no_call"}
            elif sdk == "typescript" and (
                # An Agent/IshClient call form over AgentCall, whose glue runs the agent completion entry.
                checker.typescript_agent_call_form(item, [method.get("body_excerpt") or "" for method in method_bodies])
                # A blocking agent call through the glue runSync (the Rust pump over the agent completion entry).
                or any("runSync(loadNativeAgentAddon()," in (method.get("body_excerpt") or "") for method in method_bodies)
                or (cap not in operations and any(
                    # A generated facade method running a C ABI entry point that takes host callbacks.
                    any(f"loadNativeAgentAddon().{binding}(" in (method.get("body_excerpt") or "") for binding in checker.TS_FEATURE_BINDINGS)
                    for method in method_bodies))
            ):
                detail = {**detail, "kind": "native_ffi_entrypoint"}
                evidence = {**evidence, "mapping_assessment": "staged_or_host_no_call"}
            elif sdk == "typescript" and cap == "abi.generic-operation-invocation" and any(
                # The generic client methods pass the caller's operation to the kernel's call.
                re.search(r"\b(?:callHostOperation|invokeJson|invokeRustOperation|invokeRustOperationAsync)\s*(?:<[^>(]*>)?\s*\(\s*operation\s*,", method.get("body_excerpt") or "")
                for method in method_bodies
            ):
                actual_operations = [cap]
                detail = {**detail, "kind": "named_delegate"}
                evidence = {**evidence, "mapping_assessment": "matches_actual_operation"}
            row["call_evidence"] = {
                "kind": "go_ts_source_audit",
                "evidence": {
                    "kind": detail.get("kind", "unresolved"),
                    "actual_operations": actual_operations,
                    "mapping_assessment": evidence.get("mapping_assessment"),
                },
                "method_body_evidence": method_bodies,
                "rust_dispatch_sources": {
                    operation: [
                        Path(source).resolve().relative_to(ROOT).as_posix()
                        if Path(source).is_absolute() else source
                        for source in sources
                    ]
                    for operation, sources in evidence.get("rust_dispatch_sources", {}).items()
                },
            }
            row["invocation_kind"] = detail.get("kind", "unresolved")
            row["invocation_note"] = evidence.get("mapping_assessment", "No audited invocation result.")
        else:
            evidence = checker.method_call_evidence(item, sdk_paths, all_sources, operations)
            if item.get("public_path") == "Ish.Harness.DurableWorkflow.RunHostStepAsync":
                evidence = {
                    "kind": "rust_feature_dispatch",
                    "feature": "workflows-checkpoints-approval-resume",
                    "source": "sdks/csharp/DurableWorkflow.cs",
                    "symbol": "Ish.Harness.DurableWorkflow.RunHostStepAsync",
                }
            if evidence.get("kind") in {"direct_operation", "delegated_operation"}:
                evidence["body_evidence"] = [
                    {"source": evidence["source"], "symbol": evidence["symbol"]}
                ]
            row["call_evidence"] = evidence
            row["invocation_kind"] = evidence.get("kind", "unresolved")
            row["invocation_note"] = "C#/Java method-body source lookup; see call_evidence."
        previous = existing_records.get(item["id"])
        if previous is None:
            same_path = existing_by_path.get((sdk, item.get("public_path"), row.get("declaration_kind")), [])
            previous = same_path[0] if len(same_path) == 1 else None
        if previous and isinstance(previous.get("call_evidence"), dict):
            previous_evidence = previous["call_evidence"]
            if sdk in {"go", "typescript"} and previous_evidence.get("kind") == "go_ts_source_audit":
                prev_kind = (previous_evidence.get("evidence") or {}).get("kind")
                new_kind = (row.get("call_evidence", {}).get("evidence") or {}).get("kind")
                if prev_kind == "unresolved" and new_kind not in {None, "unresolved"}:
                    pass
                else:
                    refreshed = refresh_go_ts_bodies(item, previous_evidence)
                    if not refreshed.get("method_body_evidence") and row.get("call_evidence", {}).get("method_body_evidence"):
                        refreshed["method_body_evidence"] = row["call_evidence"]["method_body_evidence"]
                    row["call_evidence"] = refreshed
                    row["invocation_kind"] = previous.get("invocation_kind", row["invocation_kind"])
            elif sdk in {"csharp", "java"}:
                # C#/Java source rows are re-derived from current overloads and
                # bounded helper paths above. Retaining a historical chain here
                # made signature changes look like ownership failures.
                pass
            elif sdk == "python" and item.get("public_path") in {
                "ish.primitives.base.minify_json_schema",
                "ish.integrations.persistence.verify_environment_integrity",
            }:
                # Keep the audited exact generated C ABI symbol/operation defined above.
                pass
            elif sdk == "python" and (row.get("call_evidence", {}).get("evidence") or {}).get("kind") in {
                "python_agent_form", "python_completion_entry_call",
            }:
                # Re-derived from (and verified against) the current source on every run.
                pass
            elif sdk == "python" and (
                (row.get("call_evidence", {}).get("evidence") or {}).get("kind")
                in {"python_c_abi_function", "python_c_abi_method"}
                and (
                    (previous_evidence.get("evidence") or {}).get("kind")
                    != (row.get("call_evidence", {}).get("evidence") or {}).get("kind")
                    or (previous_evidence.get("evidence") or {}).get("native_call")
                    != (row.get("call_evidence", {}).get("evidence") or {}).get("native_call")
                )
            ):
                # Keep newly verified C ABI binding evidence when a public helper
                # moves from a generic ABI call to a generated native binding.
                pass
            elif sdk == "python" and not isinstance(
                (previous_evidence.get("evidence") or {}).get("kind"), str
            ) and isinstance((row.get("call_evidence", {}).get("evidence") or {}).get("kind"), str):
                # Keep newly verified direct-ABI evidence when the historical
                # Python audit row was null or unresolved.
                pass
            else:
                row["call_evidence"] = previous_evidence
            if not (previous.get("invocation_kind") == "unresolved" and row.get("invocation_kind") != "unresolved"):
                row["invocation_kind"] = previous.get("invocation_kind", row["invocation_kind"])
                row["invocation_note"] = previous.get("invocation_note", row["invocation_note"])
        if sdk == "python" and item.get("public_path") == "ish.primitives.agent.Agent.run":
            row["call_evidence"] = {
                "kind": "python_source_audit",
                "evidence": {
                    "kind": "rust_runner_with_host_callback_adapter",
                    "source": "sdks/python/src/ish/primitives/agent.py",
                    "symbol": "Agent.run",
                    "trace": "Agent.run delegates to Runner.run; Runner.run builds the generated _ish_core NativeRunner and calls run_sync, which runs the C ABI completion entry point ish_ffi_agent_run_completion_v2, whose Rust chain reaches CoreRunner. Python retains host model/tool callbacks and asyncio scheduling.",
                    "bindings": completion_bindings("ish.primitives.agent.Agent.run"),
                },
            }
            row["invocation_kind"] = "rust_runner_with_host_callback_adapter"
            row["invocation_note"] = "Python assembles callback adapters; the model/tool execution loop is Rust-owned."
        if sdk == "python":
            # The outer ledger record is a Python source-audit envelope. Keep
            # its summary aligned with the concrete inner evidence kind rather
            # than carrying forward stale `unresolved` values from old runs.
            detail = (row.get("call_evidence") or {}).get("evidence")
            row["invocation_kind"] = (
                detail.get("kind") if isinstance(detail, dict) else "unresolved"
            )
        if sdk in {"go", "typescript"}:
            call_evidence = row.get("call_evidence", {})
            detail = call_evidence.get("evidence", {})
            body_rows = call_evidence.get("method_body_evidence", [])
            observed = sorted({
                operation
                for body in body_rows
                for operation in operations
                if operation in (body.get("body_excerpt") or "")
            })
            if cap in operations and cap in observed:
                detail["kind"] = "direct_operation_call"
                detail["actual_operations"] = observed
                detail["mapping_assessment"] = "matches_current_callable_body"
                call_evidence["evidence"] = detail
                row["invocation_kind"] = "direct_operation_call"
                row["invocation_note"] = "Mapped ABI operation appears in the refreshed exact callable body."
            elif item.get("public_path") == "ish.McpServer.handleRequest" and cap in operations:
                # This host callback adapter routes the request through
                # McpProtocol.serverDispatch before invoking host handlers.
                # Record that exact named-helper path rather than the stale
                # audit's direct-operation label.
                body = next(iter(body_rows), {})
                if checker.trace_go_ts_operation(
                    sdk,
                    body.get("body_excerpt") or "",
                    item.get("type"),
                    body.get("source") or "",
                    item.get("name") or "<callable>",
                    cap,
                ):
                    detail["kind"] = "named_delegate"
                    detail["actual_operations"] = [cap]
                    detail["mapping_assessment"] = "current_source_helper_chain"
                    call_evidence["evidence"] = detail
                    row["invocation_kind"] = "named_delegate"
                    row["invocation_note"] = "Request dispatch delegates through McpProtocol to the mapped Rust operation."
            elif cap in operations and detail.get("kind") not in {"staged_dto", "native_ffi_entrypoint", "no_operation_call_on_body"}:
                # The preserved audit may have classified an older version of
                # this callable as direct. Reclassify from refreshed source:
                # operation literals in a named Rust-delegating helper are
                # accepted only when the checker can currently trace that
                # exact helper chain from this declaration.
                detail["kind"] = "unresolved"
                detail["actual_operations"] = []
                # A TypeScript blocking stream member that steps the run's Rust pump (agent.stream.advance's step).
                if checker.typescript_stream_pump_step(item, [body.get("body_excerpt") or "" for body in body_rows], cap):
                    detail["kind"] = "named_delegate"
                    detail["actual_operations"] = [cap]
                for body in body_rows if detail["kind"] == "unresolved" else []:
                    if checker.verify_rust_feature_dispatch(sdk, item, body.get("body_excerpt") or "") or checker.trace_go_ts_operation(
                        sdk,
                        body.get("body_excerpt") or "",
                        item.get("type"),
                        body.get("source") or "",
                        item.get("name") or "<callable>",
                        cap,
                    ):
                        detail["kind"] = "named_delegate"
                        detail["actual_operations"] = [cap]
                        break
                detail["mapping_assessment"] = "current_source_helper_chain"
                call_evidence["evidence"] = detail
                row["invocation_kind"] = detail["kind"]
                row["invocation_note"] = "Refreshed declaration body was traced through named SDK helpers to the mapped Rust operation."
        rows.append(row)
    document = {
        "schema_version": 1,
        "description": (
            "Per-callable source evidence ledger linking each portable SDK declaration to its SDK body, "
            "binding or bridge, and Rust capability implementation. This is static source evidence, not "
            "an executable interprocedural call graph or proof of all runtime branches."
        ),
        "call_path_count": len(rows),
        "call_paths": rows,
    }
    OUTPUT.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
    print(f"Wrote {len(rows)} declaration-to-bridge-to-Rust source records: {OUTPUT.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
