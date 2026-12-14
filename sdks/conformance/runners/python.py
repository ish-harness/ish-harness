"""The Python conformance runner: one case (ISH_CONFORMANCE_CASE_FILE / ISH_CONFORMANCE_CASE_JSON) through the generated `ish` SDK.

A port of the Rust runner (sdks/conformance/rust/src): python_host.py is host.rs, python_dispatch.py (generated) is dispatch.rs,
python_surfaces.py and python_agent_host.py are main.rs's helpers, python_probes.py is leftovers.rs, uerrors.rs and the socket case.
"""

import asyncio
import base64
import collections
import functools
import hashlib
import json
import math
import os
import re
import socket
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

from ish import *
from python_host import *
from python_agent_host import *
from python_surfaces import *
from python_probes import *


def run_case():
    # ---- run_case, part 1 (main.rs: from the start of run_case to the context_document section) ----
    from ish import IshError as _IshError
    from ish import McpServer, McpServerCreateRequest, McpServerHandleRequest, PersistenceOpenConnectorRequest

    def _at(value, *path):
        """serde_json's `value[a][b]...`: a missing key, an index out of range or a non-container is null."""
        for key in path:
            if isinstance(key, int) and isinstance(value, list):
                value = value[key] if -len(value) <= key < len(value) else None
            elif isinstance(value, dict) and isinstance(key, str):
                value = value.get(key)
            else:
                return None
        return value

    def _str(value, default=""):
        """`as_str().unwrap_or(default)`."""
        return value if isinstance(value, str) else default

    def _u64(value):
        """`as_u64()`: None unless a non-negative integer."""
        return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else None

    def _list(value):
        """`as_array().cloned().unwrap_or_default()`."""
        return list(value) if isinstance(value, list) else []

    def _invoke_error(error):
        """The InvokeError of a failure (call_agent and invoke fail with it; an SDK error is turned into one)."""
        return error if isinstance(error, InvokeError) else InvokeError.from_error(error)

    def _handle_of(response):
        return _str(_at(response, "handle"))

    case_json_path = os.environ.get("ISH_CONFORMANCE_CASE_FILE")
    if case_json_path is not None:
        with open(case_json_path, encoding="utf-8") as case_file:
            case_json = case_file.read()
    else:
        case_json = env_str("ISH_CONFORMANCE_CASE_JSON")
    test_case = json.loads(case_json)
    kind = _str(test_case.get("kind"))
    mock_url = env_str("ISH_CONFORMANCE_MOCK_URL")
    owned_handles = []
    temp_guards = []

    if kind == "duplicate_tool_names":
        req = {
            "agent_name": "agent",
            "model": {
                "provider": _str(test_case.get("provider"), "openai_chat"),
                "name": _str(test_case.get("root_model"), "gpt-4.1"),
                "base_url": mock_url,
                "api_key": "conformance-test-key",
            },
            "tools": [
                {"name": "duplicate_lookup", "description": "", "parameters": {"type": "object", "properties": {}}},
                {"name": "duplicate_lookup", "description": "", "parameters": {"type": "object", "properties": {}}},
            ],
            "user_prompt": "Probe duplicate tool names.",
        }
        if test_case.get("temperature") is not None:
            req["model"]["temperature"] = test_case["temperature"]
        st = AgentCallbackState(kind, {})
        try:
            call_agent(req, False, False, False, False, st)
            err_msg = None
        except (InvokeError, _IshError) as err:
            err_msg = _invoke_error(err).message
        abi = invoke("abi.schema", {})
        return {
            "content": None,
            "stream_summary": None,
            "error": err_msg is not None,
            "error_message": err_msg,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "abi": abi,
        }

    if kind == "http_server_socket":
        results = http_server_socket_results(test_case)
        return {
            "content": None,
            "stream_summary": None,
            "error": False,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "http_socket_results": results,
            "abi": invoke("abi.schema", {}),
        }

    if kind == "http_server_host_decisions":
        # Rust owns the HTTP server decisions hosts used to make: bind defaults and the stable
        # error codes. The socket facts are the http_server_socket case.
        bind = invoke(
            "server.validate_bind",
            {"host": "0.0.0.0", "has_auth_token": True, "port": 0, "max_body_bytes": 0,
             "webhook_url": "", "public_base_url": "", "handler_timeout_ms": 1500},
        )
        bind_defaults = invoke("server.validate_bind", {})
        negative_timeout = invoke_failed("server.validate_bind", {"handler_timeout_ms": -1})
        missing_tool = invoke_failed(
            "agent.run",
            {"user_prompt": "x", "tools": [{"name": "lookup"}], "registered_tools": []},
        )
        mcp_server = McpServer.create(
            client(),
            typed(McpServerCreateRequest, {"server_name": "", "server_version": ""}),
        )
        mcp_info = to_json(mcp_server.handle(
            typed(McpServerHandleRequest, {"request": {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                                                       "params": {"protocolVersion": "2024-11-05"}}}),
            {},
            None,
        ))
        mcp_server.close()
        results = {
            "bind_resolved": bind,
            "bind_defaults": bind_defaults,
            "bind_negative_handler_timeout_rejected": negative_timeout is not None,
            "missing_tool_code": missing_tool,
            "mcp_default_identity": _at(mcp_info, "response", "result", "serverInfo", "name"),
        }
        abi = invoke("abi.schema", {})
        return {
            "content": None,
            "stream_summary": None,
            "error": False,
            "events": [],
            "tool_arguments": [],
            "tool_calls": 0,
            "http_server_policy_results": results,
            "abi": abi,
        }

    # Build history
    if kind in ("context_compaction", "context_compaction_boundary", "context_compaction_window"):
        h = [
            {"role": "system", "content": "System instruction anchor"},
            {"role": "user", "content": "Turn 1: Root objective"},
        ]
        if kind in ("context_compaction", "context_compaction_window"):
            turns = _u64(test_case.get("history_turns")) or 0
            for idx in range(turns):
                h.append({"role": "assistant", "content": f"Step {idx} completed"})
                h.append({"role": "tool", "name": "read_doc", "content": f"Document snippet {idx}"})
            h.append({"role": "user", "content": "Turn 22: What is the current summary?"})
        else:
            h.append({"role": "assistant", "content": "Prior step"})
            h.append({"role": "tool", "name": "read_doc", "content": "Prior observation"})
        history = h
    else:
        history = None
    if kind in ("observation_tombstone", "nano_preset"):
        history = [
            {"role": "tool", "name": "heavy_query", "content": "old-result:" + "x" * 120},
            {"role": "assistant", "content": "Next query"},
            {"role": "tool", "name": "heavy_query", "content": "latest-result:" + "y" * 120},
        ]

    # Build model object
    is_host_model = kind == "host_model_callback"
    if is_host_model:
        model_value = {"temperature": 0.25}
    elif kind == "model_providers_facade":
        # The run's model is what the ModelProviders facade builds: model.config's `config`, unchanged.
        model_value = _at(invoke(
            "model.config",
            {
                "provider": "openai_chat", "model": "gpt-4.1", "base_url": mock_url,
                "api_key": "conformance-test-key", "temperature": test_case.get("temperature"),
            },
        ), "config")
    elif test_case.get("model_by_name") is True:
        # A model given by name (the schema's string shorthand): Rust resolves the endpoint and key from the environment.
        model_value = _str(test_case.get("root_model"), "gpt-4.1")
    elif isinstance(test_case.get("providers"), list):
        mapped = [normalize_provider_entry(p, mock_url) for p in test_case["providers"]]
        model_value = {"providers": mapped}
    else:
        m = dict(test_case["model_options"]) if isinstance(test_case.get("model_options"), dict) else {}
        m["provider"] = _str(test_case.get("provider"), "openai_chat")
        m["name"] = _str(test_case.get("root_model"), "gpt-4.1")
        m["base_url"] = mock_url
        m["api_key"] = "conformance-test-key"
        if kind != "model_decisions_api":
            if test_case.get("retry_attempts") is not None:
                m["retry_attempts"] = test_case["retry_attempts"]
        if test_case.get("temperature") is not None:
            m["temperature"] = test_case["temperature"]
        model_value = m

    # ContextStore setup (shared or implicit)
    shared_context_handle = None
    if kind in ("portable_subagent_nested", "portable_subagent_depth", "context_result_publication", "implicit_context"):
        h = _handle_of(invoke("context.create", {}))
        owned_handles.append(h)
        if kind != "implicit_context":
            initial = test_case.get("initial_source_data")
            if isinstance(initial, dict):
                for k, v in initial.items():
                    invoke("context.set", {"handle": h, "key": k, "value": v})
        shared_context_handle = h

    # Trace store / Checkpoint store
    storage_connector_test = test_case.get("storage_connector_test") is True
    agent_trace_connector = MemoryConnector() if storage_connector_test else None
    # The store a host connector backs; it lives as long as the case so Drop never closes it early.
    connector_stores = []
    if kind == "agent_trace_context":
        if agent_trace_connector is not None:
            store = client().open_persistence_connector(
                typed(PersistenceOpenConnectorRequest, {"mode": "Memory", "capacity": 128, "overflow_policy": "Reject"}),
                agent_trace_connector.handler(),
                None,
            )
            h = store.handle_id()
            connector_stores.append(store)
        else:
            h = _handle_of(invoke("persistence.create", {"mode": "Memory"}))
        owned_handles.append(h)
        agent_trace_handle = h
    else:
        agent_trace_handle = None

    needs_checkpoint = kind in ("agent_checkpoint", "agent_checkpoint_stream") or test_case.get("agent_checkpoint_reconcile") is True
    if needs_checkpoint:
        cp_dir = Path(unique_temp_dir("ish-conformance-checkpoint-store-"))
        db_path = cp_dir / "runner-checkpoint.sqlite"
        temp_guards.append(TempDirGuard(cp_dir))
        h = _handle_of(invoke("persistence.create", {"path": str(db_path), "mode": "DiskSync"}))
        owned_handles.append(h)
        checkpoint_handle = h
    else:
        checkpoint_handle = None

    if kind == "plan_agent_tool":
        h = _handle_of(invoke("plan.create", {}))
        owned_handles.append(h)
        planning_handle = h
    else:
        planning_handle = None

    # Memory store
    if test_case.get("durable_memory") is True:
        directory = Path(tempfile.gettempdir()) / f"ish-conformance-memory-db-{uuid.uuid4()}"
        directory.mkdir(parents=True, exist_ok=True)
        temp_guards.append(TempDirGuard(directory))
        handle = _handle_of(invoke("persistence.create", {"path": str(directory / "memory.sqlite3"), "mode": "DiskSync"}))
        owned_handles.append(handle)
        durable_memory_persistence_handle = handle
    else:
        durable_memory_persistence_handle = None
    if test_case.get("memory_store") is True:
        memory_args = {"default_scope": "team"}
        if durable_memory_persistence_handle is not None:
            memory_args["persistence_handle"] = durable_memory_persistence_handle
            memory_args["namespace"] = "conformance-memory-user-a"
        h = _handle_of(invoke("memory.create", memory_args))
        owned_handles.append(h)
        invoke("memory.store", {"handle": h, "key": "default-note", "content": "Remember the shared API."})
        invoke("memory.store", {"handle": h, "key": "invoice", "content": "Quartz ledger invoice INV-42.", "scope": "project"})
        invoke("memory.store", {"handle": h, "key": "empty-scope-note", "content": "A deliberate empty scope.", "scope": ""})
        portable_memory_handle = h
    else:
        portable_memory_handle = None

    # SkillCatalog
    if kind in ("skill_tool_activation", "skill_tool_roundtrip", "skill_bundle_tool_activation"):
        h = _handle_of(invoke("skills.create", {}))
        owned_handles.append(h)
        invoke(
            "skills.register",
            {
                "handle": h,
                "name": "incident-review",
                "description": "Review incident evidence",
                "content": "Use the timestamped source notes.",
            },
        )
        if kind == "skill_tool_roundtrip":
            root = Path(unique_temp_dir("ish-conformance-agent-skill-"))
            skill_dir = root / "field-guide"
            ref_dir = skill_dir / "references"
            ref_dir.mkdir(parents=True, exist_ok=True)
            (skill_dir / "SKILL.md").write_text(
                "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n",
                encoding="utf-8",
            )
            (ref_dir / "trace.md").write_text("trace-id: span-7\n", encoding="utf-8")
            invoke("skills.add_search_path", {"handle": h, "path": str(root)})
            temp_guards.append(TempDirGuard(root))
        skill_catalog_handle = h
    else:
        skill_catalog_handle = None

    # Security / ObjectTable / BlobTable handles attached to Agent
    if kind == "secret_masker_attachment":
        h = _handle_of(invoke("security.masker.create", {"known_secrets": ["private-token-456"]}))
        owned_handles.append(h)
        attached_secret_masker_handle = h
    else:
        attached_secret_masker_handle = None

    if kind == "data_policy_handle_attachment":
        h = _handle_of(invoke("data_policy.create", {"mask_secrets": True, "mask_pii": True}))
        owned_handles.append(h)
        attached_data_policy_handle = h
    else:
        attached_data_policy_handle = None

    if kind in ("object_table_handle_resolution", "object_table_binary_reference_resolution"):
        h = _handle_of(invoke("data.object.create", {}))
        owned_handles.append(h)
        store_payload = {"handle": h}
        if test_case.get("object_table_payload_bytes") is not None:
            store_payload["bytes"] = test_case["object_table_payload_bytes"]
        else:
            store_payload["text"] = test_case.get("object_table_payload")
        reference = _str(_at(invoke("data.object.store", store_payload), "reference"))
        if reference != test_case.get("object_table_reference") or not isinstance(test_case.get("object_table_reference"), str):
            raise InvokeError(f"object table reference mismatch: {reference}")
        attached_object_table_handle = h
    else:
        attached_object_table_handle = None

    blob_table_handle = None
    if kind == "blob_table_reference_resolution":
        dir_ = test_case.get("storage_path")
        h = _handle_of(invoke("data.blob.create", {} if dir_ is None else {"directory": dir_}))
        owned_handles.append(h)
        store_payload = {"handle": h}
        if test_case.get("blob_payload_bytes") is not None:
            store_payload["bytes"] = test_case["blob_payload_bytes"]
        else:
            store_payload["text"] = test_case.get("blob_payload")
        reference = _str(_at(invoke("data.blob.store", store_payload), "reference"))
        if reference != test_case.get("blob_reference") or not isinstance(test_case.get("blob_reference"), str):
            raise InvokeError(f"blob table reference mismatch: {reference}")
        blob_table_handle = h
    elif kind == "auto_virtualize_large_tool_output":
        h = _handle_of(invoke("data.blob.create", {}))
        owned_handles.append(h)
        blob_table_handle = h

    # Tools list
    configured_tools = []
    tool_flags = dict(test_case["tool_flags"]) if isinstance(test_case.get("tool_flags"), dict) else {}

    if kind == "skill_bundle_tool_activation":
        sc_h = skill_catalog_handle
        configured_tools.append({
            "name": "review_document",
            "description": "Review a case document.",
            "parameters": {"type": "object", "properties": {"case_id": {"type": "string"}}, "required": ["case_id"]},
            "requires_skill": "incident-review",
            "skill_catalog_handle": sc_h,
        })
    if kind == "host_model_callback":
        configured_tools.append({
            "name": "lookup",
            "description": "Look up a host model callback fixture.",
            "parameters": {"type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]},
        })
    if kind == "speculative_prefetch":
        configured_tools.append({
            "name": "read_metrics",
            "description": "Read system metrics",
            "parameters": {"type": "object", "properties": {}},
            "read_only": True,
        })
        configured_tools.append({
            "name": "write_metrics",
            "description": "Write system metrics",
            "parameters": {"type": "object", "properties": {}},
            "read_only": False,
        })
    if kind == "tool_metadata_batch":
        for name in ["metadata_a", "metadata_b"]:
            def_ = {
                "name": name,
                "description": "Observe tool metadata scheduling.",
                "parameters": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
            }
            for k, v in tool_flags.items():
                def_[k] = v
            configured_tools.append(def_)
    if kind == "portable_subagent_tool_allowlist":
        configured_tools.append({
            "name": "echo",
            "description": "Echo the supplied value",
            "parameters": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
        })
        configured_tools.append({
            "name": "flaky_query",
            "description": "Look up a record.",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]},
        })
    if kind in ("auto_virtualize_large_tool_output", "context_offload_tool_output"):
        configured_tools.append({
            "name": "large_output",
            "description": "Return a long record body.",
            "parameters": {"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]},
        })
    if kind in ("tool_array_strategies", "tool_array_zip_unequal", "tool_array_empty"):
        strategies = ["zip", "cartesian_product"] if kind == "tool_array_strategies" else ["zip"]
        for strategy in strategies:
            configured_tools.append({
                "name": "zip_pairs" if strategy == "zip" else "cartesian_pairs",
                "description": "Pair corresponding entries." if strategy == "zip" else "Pair every left and right entry.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "left": {"type": "array", "items": {"type": "string"}},
                        "right": {"type": "array", "items": {"type": "string"}},
                    },
                    "required": ["left", "right"],
                },
                "unfoldable": True,
                "unfold_strategy": strategy,
            })
    if kind == "tool_array_invalid_strategy":
        configured_tools.append({
            "name": "invalid_pairs",
            "description": "Pair arrays with an invalid strategy.",
            "parameters": {
                "type": "object",
                "properties": {
                    "left": {"type": "array", "items": {"type": "string"}},
                    "right": {"type": "array", "items": {"type": "string"}},
                },
                "required": ["left", "right"],
            },
            "unfoldable": True,
            "unfold_strategy": "invalid",
        })
    if kind == "tool_errors":
        configured_tools.append({
            "name": "failing_lookup",
            "description": "Look up a record; this one always fails.",
            "parameters": {
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"],
            },
        })
    if kind in ("tool_array_fanout", "tool_array_fanout_limit"):
        configured_tools.append({
            "name": "batch_lookup",
            "description": "Look up each supplied record.",
            "parameters": {
                "type": "object",
                "properties": {"items": {"type": "array", "items": {"type": "string"}}},
                "required": ["items"],
            },
            "unfoldable": True,
        })
    if kind == "circuit_breaker":
        configured_tools.append({
            "name": "flaky_query",
            "description": "Look up a record.",
            "parameters": {
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"],
            },
        })
    elif kind in (
        "tool_lifecycle",
        "tool_input_guardrail",
        "tool_input_guardrail_denied_command",
        "tool_output_guardrail",
        "literal_argument_sanitization",
        "data_policy_handle_attachment",
        "object_table_handle_resolution",
        "object_table_binary_reference_resolution",
        "blob_table_reference_resolution",
        "known_secret_masking",
        "secret_masker_attachment",
        "sovereign_secret_masking",
        "provider_tool_call",
        "source_register_resolution",
        "context_result_publication",
        "approved_action_tool",
    ):
        props = {"value": {"type": "string"}}
        if kind == "source_register_resolution":
            props["worker_id"] = {"type": "integer"}
        configured_tools.append({
            "name": "echo",
            "description": "Execute an approved action." if kind == "approved_action_tool" else "Echo the supplied value",
            "parameters": {
                "type": "object",
                "properties": props,
                "required": ["value"],
            },
            "raw_handles": kind == "source_register_resolution",
            "requires_approval": kind == "approved_action_tool",
        })

    if portable_memory_handle is not None:
        t = _list(_at(invoke("memory.agent_tools", {"handle": portable_memory_handle}), "tools"))
        configured_tools.extend(t)
    if planning_handle is not None:
        t = _list(_at(invoke("plan.agent_tools", {"handle": planning_handle}), "tools"))
        configured_tools.extend(t)
    if skill_catalog_handle is not None:
        st = _list(_at(invoke("skills.agent_tools", {"handle": skill_catalog_handle, "max_active": 1}), "tools"))
        if kind == "host_subagent_callback":
            configured_tools = [t for t in configured_tools if _at(t, "name") != "task"]
        # Prepend skills tools before configured_tools (matches TS line 1186)
        st.extend(configured_tools)
        configured_tools = st
    if kind == "host_subagent_callback":
        configured_tools = [t for t in configured_tools if _at(t, "name") != "task"]
        params = _at(invoke("subagent.task.schema", {"subagents": {"reviewer": "Review source evidence"}}), "parameters")
        configured_tools.append({
            "name": "task",
            "description": "Delegate a task to a specialized autonomous subagent ('reviewer'). Provide subagent_name and prompt.",
            "parameters": params,
            "return_direct": True,
        })

    agent_name = _str(test_case.get("agent_name"), "agent")

    if shared_context_handle is not None:
        ctx_tools = _list(_at(invoke("context.agent_tools", {"handle": shared_context_handle, "agent_name": agent_name}), "tools"))
        ctx_names = {t["name"] for t in ctx_tools if isinstance(_at(t, "name"), str)}
        configured_tools = [t for t in configured_tools if not (isinstance(_at(t, "name"), str) and t["name"] in ctx_names)]
        configured_tools.extend(ctx_tools)

    # Build instructions / system_prompt
    omit_sys = test_case.get("omit_system_prompt") is True
    base_parts = []
    if not omit_sys:
        base_parts.append("Follow the user instruction exactly.")
        if portable_memory_handle is not None:
            block = _str(_at(invoke("memory.prompt", {"handle": portable_memory_handle}), "prompt_block"))
            if block:
                base_parts.append(block)
    base_instructions = "" if omit_sys else "\n\n".join(base_parts)
    if skill_catalog_handle is not None:
        sc_prompt = _str(_at(invoke("skills.prompt", {"handle": skill_catalog_handle}), "prompt"))
        if sc_prompt and "### Available Skills (Progressive Disclosure)" not in base_instructions:
            if not base_instructions:
                base_instructions = sc_prompt
            else:
                base_instructions = f"{base_instructions}\n\n{sc_prompt}"

    rust_subagents = build_subagents_json(test_case, mock_url)
    prompt_subagents = [(_str(_at(s, "name")), _str(_at(s, "description"))) for s in rust_subagents]
    if kind == "host_subagent_callback":
        prompt_subagents.append(("reviewer", "Review source evidence"))

    if shared_context_handle is not None:
        cp = _str(_at(invoke("context.prompt", {"handle": shared_context_handle}), "prompt"))
        context_block = cp if cp else None
    else:
        context_block = None

    if shared_context_handle is None and not prompt_subagents:
        if omit_sys and skill_catalog_handle is None:
            system_prompt = None
        else:
            system_prompt = base_instructions
    else:
        system_prompt = assemble_agent_prompt(base_instructions, prompt_subagents, context_block)

    # Build base agent request object
    agent_req = {}
    agent_req["agent_name"] = agent_name
    agent_req["model"] = model_value
    if system_prompt is not None:
        agent_req["system_prompt"] = system_prompt
    agent_req["user_prompt"] = _str(test_case.get("user_prompt"), "Return the expected response.")
    if configured_tools:
        agent_req["tools"] = configured_tools
    if history is not None:
        agent_req["history"] = list(history)
    if kind == "speculative_prefetch":
        agent_req["speculative_draft_model"] = {
            "provider": "openai_chat",
            "name": "draft-model",
            "base_url": mock_url,
            "api_key": "conformance-test-key",
            "retry_attempts": 0,
            "temperature": 0,
        }
        agent_req["speculative_gate"] = "read_only"
    if attached_secret_masker_handle is not None:
        agent_req["secret_masker_handle"] = attached_secret_masker_handle
    if attached_data_policy_handle is not None:
        agent_req["data_policy_handle"] = attached_data_policy_handle
    if attached_object_table_handle is not None:
        agent_req["object_table_handle"] = attached_object_table_handle
    if blob_table_handle is not None:
        agent_req["blob_table_handle"] = blob_table_handle
    if shared_context_handle is not None:
        agent_req["context_handle"] = shared_context_handle
    if skill_catalog_handle is not None:
        agent_req["skill_catalog_handle"] = skill_catalog_handle
        agent_req["max_active_skills"] = 1
    persistence_for_agent = agent_trace_handle if agent_trace_handle is not None else checkpoint_handle
    if persistence_for_agent is not None:
        agent_req["persistence_handle"] = persistence_for_agent
    if rust_subagents:
        agent_req["subagents"] = rust_subagents
    if kind in ("artifact_barrier", "artifact_barrier_complete"):
        agent_req["artifact_barrier"] = True
        agent_req["expected_artifacts"] = [test_case.get("artifact_path")]
    copy_agent_fields(test_case, agent_req)
    if kind in ("host_subagent_normalized_arguments", "host_subagent_unknown_name", "host_subagent_nested_depth"):
        agent_req["host_subagents"] = [{
            "name": "reviewer",
            "description": "Review source evidence",
            "return_direct": kind == "host_subagent_normalized_arguments",
        }]
        agent_req["registered_tools"] = []
    if kind == "host_tool_unregistered":
        # A descriptor with neither an operation nor a host function: Rust rejects it before any model call.
        agent_req["tools"] = [{
            "name": "lookup",
            "description": "Look up a record.",
            "parameters": {"type": "object", "properties": {}},
        }]
        agent_req["registered_tools"] = []

    has_policy = kind == "literal_argument_sanitization"
    has_lifecycle = kind in ("model_lifecycle", "tool_lifecycle", "before_model_failure", "provider_failure")

    state = AgentCallbackState(kind, tool_flags)
    state.nested_model = agent_req.get("model")
    if kind == "host_subagent_unknown_name":
        state.host_subagent_results = {"host_invocations": 0}
    if kind == "host_subagent_nested_depth":
        state.host_subagent_results = {"outer_invocations": 0}

    result = None
    failed = False
    error_message = None
    raised_error = False
    raised_callback_id = None
    raised_code = None
    stream_summary = None
    streamed_content = None
    stream_metrics = None
    model_config_errors = None
    implicit_context_results = None
    trace_context_results = None
    storage_connector_results = None
    checkpoint_results = None
    context_result_publication = None
    decision_results = None
    otel_resolution = None
    otel_wrapper_resolution = None
    otel_lifecycle_spans = None
    otel_network_export = None
    otel_metrics_snapshot = None
    otel_direct_metrics_snapshot = None
    otel_direct_metrics_closed_rejected = None

    if kind in ("fractional_model_options", "model_option_probes"):
        default_probes = {"retry_attempts": [1.5], "max_output_tokens": [1.5]}
        probes = test_case.get("model_option_probes")
        if not isinstance(probes, dict):
            probes = default_probes
        errors_map = {}
        for field, values in probes.items():
            errs = []
            for val in _list(values):
                m = {
                    "provider": "openai_chat",
                    "model": "gpt-4.1",
                    "base_url": mock_url,
                    "api_key": "conformance-test-key",
                }
                m[field] = val
                probe_req = {
                    "agent_name": "model-option-probes",
                    "model": m,
                    "system_prompt": "Follow the user instruction exactly.",
                    "user_prompt": "Return the expected response.",
                }
                try:
                    invoke("agent.run", probe_req)
                    errs.append(None)
                except InvokeError as err:
                    errs.append(err.message)
            if kind == "fractional_model_options":
                errors_map[field] = errs[0] if errs else None
            else:
                errors_map[field] = errs
        model_config_errors = errors_map
    elif kind in ("provider_model_name_default", "provider_inference"):
        if kind == "provider_model_name_default":
            mc = {
                "provider": "openai_chat",
                "base_url": mock_url,
                "api_key": "conformance-test-key",
            }
        else:
            m = dict(test_case["model_config"]) if isinstance(test_case.get("model_config"), dict) else {}
            m["base_url"] = mock_url
            mc = m
        try:
            res = invoke(
                "agent.run",
                {
                    "agent_name": "provider-default-probe",
                    "model": mc,
                    "system_prompt": "Follow the user instruction exactly.",
                    "user_prompt": "Return the expected response.",
                    "max_turns": 1,
                },
            )
            streamed_content = res.get("content") if isinstance(res, dict) and isinstance(res.get("content"), str) else None
            result = res
        except InvokeError as err:
            failed = True
            error_message = err.message
    elif test_case.get("agent_checkpoint_reconcile") is True:
        cp_h = checkpoint_handle
        run_id = _str(_at(test_case, "agent_options", "checkpoint_run_id"))
        try:
            res = call_agent(dict(agent_req), False, has_policy, has_lifecycle, is_host_model, state)
            result = res
            failed = False
            error_message = "provider failure was expected"
        except (InvokeError, _IshError) as err:
            failed = True
            error_message = _invoke_error(err).message
        before = _at(invoke("runner.checkpoint.get", {"handle": cp_h, "run_id": run_id}), "checkpoint")
        if before is None:
            raise InvokeError("provider failure did not persist a runner checkpoint")
        seq = (_u64(_at(before, "sequence")) or 0) + 1
        rev = _u64(_at(before, "revision")) or 0
        cp_state = {
            "checkpoint_version": 1,
            "sequence": seq,
            "conformance": "verified",
            "details": {"mode": "explicit-reconciliation"},
        }
        after = _at(invoke(
            "runner.checkpoint.reconcile",
            {
                "handle": cp_h,
                "run_id": run_id,
                "expected_revision": rev,
                "sequence": seq,
                "state": cp_state,
            },
        ), "checkpoint")
        invoke("persistence.flush", {"handle": cp_h})
        try:
            parsed_state = json.loads(_str(_at(after, "state_json"), "null"))
        except ValueError:
            parsed_state = None
        checkpoint_results = {
            "checkpoint_status_before": _at(before, "status"),
            "checkpoint_status_after": _at(after, "status"),
            "revision_incremented": _u64(_at(after, "revision")) == rev + 1,
            "sequence_incremented": _u64(_at(after, "sequence")) == seq,
            "reconciled_state_preserved": canonical_json(parsed_state) == canonical_json(cp_state),
        }
    elif kind in ("agent_checkpoint", "agent_checkpoint_stream"):
        cp_h = checkpoint_handle
        run_id = _str(_at(test_case, "agent_options", "checkpoint_run_id"))
        req1 = dict(agent_req)
        req2 = dict(agent_req)
        req2["resume_checkpoint"] = True
        if kind == "agent_checkpoint_stream":
            call_agent(req1, True, has_policy, has_lifecycle, is_host_model, state)
            fc = state.streamed_content
            state.streamed_content = None
            state.stream_summary.clear()
            state.stream_metrics = None
            second_res = call_agent(req2, True, has_policy, has_lifecycle, is_host_model, state)
            rc = state.streamed_content
            state.streamed_content = None
            sm = state.stream_metrics
            state.stream_metrics = None
            first_content, resumed_content, res_val = fc, rc, (sm if sm is not None else second_res)
        else:
            r1 = call_agent(req1, False, has_policy, has_lifecycle, is_host_model, state)
            r2 = call_agent(req2, False, has_policy, has_lifecycle, is_host_model, state)
            fc = _at(r1, "content") if isinstance(_at(r1, "content"), str) else None
            rc = _at(r2, "content") if isinstance(_at(r2, "content"), str) else None
            first_content, resumed_content, res_val = fc, rc, r2
        result = res_val
        cp = _at(invoke("runner.checkpoint.get", {"handle": cp_h, "run_id": run_id}), "checkpoint")
        invoke("persistence.flush", {"handle": cp_h})
        missing_is_null = _at(invoke(
            "runner.checkpoint.get",
            {"handle": cp_h, "run_id": "missing-conformance-run"},
        ), "checkpoint") is None
        try:
            invoke(
                "runner.checkpoint.reconcile",
                {
                    "handle": cp_h,
                    "run_id": "missing-conformance-run",
                    "expected_revision": 1,
                    "sequence": 0,
                    "state": {"checkpoint_version": 1},
                },
            )
            missing_rec_err = ""
        except InvokeError as err:
            missing_rec_err = err.message
        checkpoint_results = {
            "first_content": first_content,
            "resumed_content": resumed_content,
            "checkpoint_status": _at(cp, "status"),
            "checkpoint_present": cp is not None,
            "store_flush_succeeded": True,
            "missing_get_is_null": missing_is_null,
            "missing_reconcile_rejected": bool(missing_rec_err),
            "missing_reconcile_error_contains": "does not exist" if "does not exist" in missing_rec_err else "",
        }
    elif kind == "otel_exporter_preset_resolution":
        reqs = _list(test_case.get("otel_requests"))
        resolutions = []
        for r in reqs:
            resolutions.append(invoke("otel.resolve_exporter", r))
        otel_resolution = resolutions

        wrapper_resolved = invoke(
            "otel.resolve_exporter",
            {
                "preset": "langtrace",
                "api_key": "trace-token",
                "headers": {"x-custom": "kept"},
            },
        )
        wrapper_headers = {}
        hmap = _at(wrapper_resolved, "headers")
        if isinstance(hmap, dict):
            for k, v in hmap.items():
                if k.lower() != "content-type":
                    wrapper_headers[k] = v
        otel_wrapper_resolution = {
            "endpoint": _at(wrapper_resolved, "endpoint"),
            "headers": wrapper_headers,
        }

        contexts = _list(test_case.get("otel_lifecycle_contexts"))
        first_ctx = _at(contexts[0], "context")
        standard_spans = []
        genai_spans = []
        for entry in contexts:
            ev = _str(_at(entry, "event"))
            if ev in ("after_model", "after_tool", "model_error", "tool_error"):
                standard_spans.append(invoke(
                    "otel.lifecycle_span",
                    {
                        "service_name": "conformance-otel",
                        "mode": "full",
                        "context": _at(entry, "context"),
                        "genai": False,
                        "now_ns": now_ns(),
                    },
                ))
                genai_spans.append(invoke(
                    "otel.lifecycle_span",
                    {
                        "service_name": "conformance-otel",
                        "mode": "full",
                        "context": _at(entry, "context"),
                        "genai": True,
                        "now_ns": now_ns(),
                    },
                ))
        otel_lifecycle_spans = {
            "standard": standard_spans,
            "genai": genai_spans,
        }

        span = invoke(
            "otel.lifecycle_span",
            {
                "service_name": "conformance-otel-network",
                "mode": "digest",
                "context": first_ctx,
                "genai": False,
                "now_ns": now_ns(),
            },
        )
        export_payload = invoke(
            "otel.export_payload",
            {
                "service_name": "conformance-otel-network",
                "spans": [span],
            },
        )
        try:
            export_request = urllib.request.Request(
                f"{mock_url}/traces",
                data=json.dumps(export_payload).encode("utf-8"),
                headers={"Content-Type": "application/json", "x-conformance-export": "kept"},
                method="POST",
            )
            with urllib.request.urlopen(export_request, timeout=5) as export_response:
                export_response.read()
        except Exception:
            pass
        try:
            with urllib.request.urlopen(f"{mock_url}/__wait_for_otel", timeout=5) as barrier_response:
                barrier_body = barrier_response.read()
        except Exception as e:
            raise InvokeError(f"otel barrier failed: {e}")
        try:
            barrier = json.loads(barrier_body)
        except ValueError as e:
            raise InvokeError(f"otel barrier json failed: {e}")
        cap = _at(barrier, "requests", 0)
        payload = _at(cap, "body")
        resource_spans = _list(_at(payload, "resourceSpans"))
        first_rs = resource_spans[0] if resource_spans else None
        scope_spans = _list(_at(first_rs, "scopeSpans"))
        spans = _list(_at(scope_spans[0], "spans")) if scope_spans else []
        res_attrs = _list(_at(first_rs, "resource", "attributes"))
        svc_name = next(
            (_at(a, "value", "stringValue") for a in res_attrs if _at(a, "key") == "service.name"),
            None,
        )
        if not isinstance(svc_name, str):
            svc_name = None
        ctype = _str(_at(cap, "headers", "content-type")).split(";")[0]
        span_name = _at(spans[0], "name") if spans else None
        otel_network_export = {
            "request_count": len(_list(_at(barrier, "requests"))),
            "content_type": ctype,
            "custom_header": _at(cap, "headers", "x-conformance-export"),
            "service_name": svc_name,
            "span_count": len(spans),
            "span_name": span_name if isinstance(span_name, str) else None,
        }

        metrics_h = _handle_of(invoke("metrics.create", {}))
        for entry in contexts:
            invoke(
                "metrics.on_lifecycle",
                {
                    "handle": metrics_h,
                    "request": {
                        "phase": _at(entry, "metrics_phase"),
                        "context": _at(entry, "context"),
                    },
                },
            )
        otel_metrics_snapshot = invoke("metrics.snapshot", {"handle": metrics_h})
        invoke("handle.close", {"handle": metrics_h})

        direct_h = _handle_of(invoke("metrics.create", {}))
        invoke("metrics.record_call", {"handle": direct_h, "entity_type": "model", "duration_ms": 125})
        invoke("metrics.record_call", {"handle": direct_h, "entity_type": "tool", "duration_ms": 21})
        invoke("metrics.record_error", {"handle": direct_h})
        otel_direct_metrics_snapshot = invoke("metrics.snapshot", {"handle": direct_h})
        invoke("handle.close", {"handle": direct_h})
        try:
            invoke("metrics.snapshot", {"handle": direct_h})
            otel_direct_metrics_closed_rejected = False
        except InvokeError:
            otel_direct_metrics_closed_rejected = True
    elif kind == "model_decisions_api":
        req = {
            "provider": test_case.get("provider"),
            "model": test_case.get("model"),
            "base_url": mock_url,
            "api_key": "conformance-test-key",
            "input": test_case.get("input"),
            "questions": test_case.get("questions"),
        }
        if test_case.get("timeout") is not None:
            req["timeout"] = test_case["timeout"]
        if test_case.get("retry_attempts") is not None:
            req["retry_attempts"] = test_case["retry_attempts"]
        try:
            resp = invoke("model.decide", req)
            decision_results = {
                "model": _at(resp, "model"),
                "provider": _at(resp, "provider"),
                "answers": _at(resp, "answers"),
                "input_tokens": _at(resp, "input_tokens"),
                "output_tokens": _at(resp, "output_tokens"),
            }
        except InvokeError as err:
            failed = True
            error_message = err.message
    elif kind == "provider_streaming":
        try:
            call_agent(dict(agent_req), True, has_policy, has_lifecycle, is_host_model, state)
            stream_summary = list(state.stream_summary)
            streamed_content = state.streamed_content
            state.streamed_content = None
            stream_metrics = state.stream_metrics
            state.stream_metrics = None
        except (InvokeError, _IshError) as err:
            failed = True
            error_message = _invoke_error(err).message
            ss = list(state.stream_summary)
            stream_summary = ss if ss else None
    elif kind == "implicit_context":
        req1 = dict(agent_req)
        req2_map = dict(agent_req)
        req2_map["user_prompt"] = _str(test_case.get("second_prompt"), "Read the shared value.")
        try:
            first = call_agent(req1, False, has_policy, has_lifecycle, is_host_model, state)
            if shared_context_handle is not None:
                cp = _str(_at(invoke("context.prompt", {"handle": shared_context_handle}), "prompt"))
                cb = cp if cp else None
                sp2 = assemble_agent_prompt(base_instructions, prompt_subagents, cb)
                req2_map["system_prompt"] = sp2
            second = call_agent(req2_map, False, has_policy, has_lifecycle, is_host_model, state)
            implicit_context_results = {
                "first_content": _at(first, "content"),
                "second_content": _at(second, "content"),
                "first_tool_calls": _at(first, "tool_calls_count"),
                "second_tool_calls": _at(second, "tool_calls_count"),
            }
            result = second
        except (InvokeError, _IshError) as err:
            failed = True
            error_message = _invoke_error(err).message
    else:
        run_req = dict(agent_req)
        if kind == "agent_trace_context":
            run_req["trace_context"] = test_case.get("trace_context")
        try:
            res = call_agent(run_req, False, has_policy, has_lifecycle, is_host_model, state)
            run_failure = None
        except (InvokeError, _IshError) as err:
            res = None
            run_failure = _invoke_error(err)
        if run_failure is None:
            if kind == "agent_trace_context":
                th = agent_trace_handle
                tp = _str(_at(test_case, "trace_context", "traceparent"))
                tp_parts = tp.split("-")
                trace_id = tp_parts[1] if len(tp_parts) > 1 else ""
                spans = _list(_at(invoke("persistence.span.list", {"handle": th, "trace_id": trace_id}), "spans"))
                roots = [s for s in spans if _at(s, "entity_type") == "agent_run"]
                tr = {
                    "trace_id": trace_id,
                    "root_parent_span_id": _at(roots[0], "parent_span_id") if roots else None,
                    "root_span_count": len(roots),
                    "model_span_count": len([s for s in spans if _at(s, "entity_type") == "model"]),
                }
                sid = _at(test_case, "agent_options", "session_id")
                if isinstance(sid, str):
                    msgs = _list(_at(invoke("persistence.session.get_messages", {"handle": th, "session_id": sid}), "messages"))
                    tr["session_message_roles"] = [_at(m, "role") for m in msgs]
                    tr["session_user_content"] = next((_at(m, "content") for m in msgs if _at(m, "role") == "user"), None)
                    tr["session_assistant_content"] = next((_at(m, "content") for m in msgs if _at(m, "role") == "assistant"), None)
                trace_context_results = tr
                if storage_connector_test:
                    invoke(
                        "persistence.snapshot.save",
                        {"handle": th, "snapshot_id": "connector-cas", "payload": {"value": 1}, "updated_at": 1},
                    )
                    approval = invoke(
                        "persistence.snapshot.claim_resume",
                        {"handle": th, "snapshot_id": "connector-cas", "expected_revision": 1, "claim_token": "connector-owner"},
                    )
                    first = invoke(
                        "persistence.snapshot.save_claimed",
                        {"handle": th, "snapshot_id": "connector-cas", "expected_revision": 1,
                         "claim_token": "connector-owner", "payload": {"value": 2}, "updated_at": 2},
                    )
                    stale = invoke(
                        "persistence.snapshot.save_claimed",
                        {"handle": th, "snapshot_id": "connector-cas", "expected_revision": 1,
                         "claim_token": "stale-owner", "payload": {"value": 3}, "updated_at": 3},
                    )
                    duplicate = invoke(
                        "persistence.snapshot.claim_resume",
                        {"handle": th, "snapshot_id": "connector-cas", "expected_revision": 2, "claim_token": "approval-duplicate"},
                    )
                    finished = invoke(
                        "persistence.snapshot.finish_resume",
                        {"handle": th, "snapshot_id": "connector-cas", "claim_token": "connector-owner", "status": "completed"},
                    )
                    trace_rows = invoke("persistence.trace.list", {"handle": th, "limit": 100})
                    span_rows = invoke("persistence.span.list", {"handle": th, "trace_id": trace_id})
                    session_id = _str(_at(test_case, "agent_options", "session_id"))
                    messages = invoke("persistence.session.get_messages", {"handle": th, "session_id": session_id})
                    stale_saved = _at(stale, "saved")
                    duplicate_claimed = _at(duplicate, "claimed")
                    storage_connector_results = {
                        "trace_count": len(_list(_at(trace_rows, "traces"))),
                        "span_count": len(_list(_at(span_rows, "spans"))),
                        "session_message_count": len(_list(_at(messages, "messages"))),
                        "snapshot_first_claim_saved": _at(first, "saved"),
                        "snapshot_stale_claim_rejected": not (stale_saved if isinstance(stale_saved, bool) else True),
                        "approval_resume_claimed": _at(approval, "claimed"),
                        "approval_resume_duplicate_rejected": not (duplicate_claimed if isinstance(duplicate_claimed, bool) else True),
                        "approval_resume_finished": _at(finished, "finished"),
                    }
                    checkpoint_present = False
                    checkpoint_digest_rejected = False
                    if agent_trace_connector is not None:
                        run_id = _str(_at(test_case, "agent_options", "checkpoint_run_id"))
                        checkpoint_record = agent_trace_connector.get("runner_checkpoints", run_id)
                        checkpoint_present = checkpoint_record is not None
                        if checkpoint_record is not None:
                            row = dict(checkpoint_record)
                            row["state_sha256"] = "0" * 64
                            agent_trace_connector.put("runner_checkpoints", run_id, row)
                            try:
                                invoke("runner.checkpoint.get", {"handle": th, "run_id": run_id})
                                checkpoint_digest_rejected = False
                            except InvokeError:
                                checkpoint_digest_rejected = True
                        else:
                            checkpoint_digest_rejected = False
                    try:
                        invoke("handle.close", {"handle": th})
                    except InvokeError:
                        pass
                    try:
                        invoke("persistence.trace.list", {"handle": th, "limit": 10})
                        post_close_rejected = False
                    except InvokeError:
                        post_close_rejected = True
                    if storage_connector_results is not None:
                        storage_connector_results["checkpoint_present"] = checkpoint_present
                        storage_connector_results["checkpoint_digest_rejected"] = checkpoint_digest_rejected
                        storage_connector_results["post_close_rejected"] = post_close_rejected
            result = res
        else:
            err = run_failure
            failed = True
            # The SDK keeps the host error that failed the run as the error's cause.
            raised_callback_id = 1 if err.cause is not None else None
            raised_error = True
            raised_code = (err.code or None)
            error_message = err.message

    if kind == "context_result_publication" and not failed:
        if shared_context_handle is not None:
            entry = _at(invoke("context.get", {"handle": shared_context_handle, "key": "echo"}), "entry")
            context_result_publication = {
                "value": _at(entry, "value"),
                "author": _at(entry, "author"),
            }

    state_val = None
    durable_state_results = None
    if test_case.get("context_state") is True:
        h = _handle_of(invoke("context.create", {}))
        rev = _at(invoke("context.set", {"handle": h, "key": "conformance", "value": test_case.get("context_value")}), "revision")
        entry = _at(invoke("context.get", {"handle": h, "key": "conformance"}), "entry")
        existed = _at(invoke("context.has", {"handle": h, "key": "conformance"}), "exists")
        deleted = _at(invoke("context.delete", {"handle": h, "key": "conformance"}), "deleted")
        exists_after = _at(invoke("context.has", {"handle": h, "key": "conformance"}), "exists")
        state_val = {
            "revision": rev,
            "value": _at(entry, "value"),
            "existed": existed,
            "deleted": deleted,
            "exists_after_delete": exists_after,
        }
        invoke("handle.close", {"handle": h})
        if test_case.get("durable_state") is True:
            directory = Path(tempfile.gettempdir()) / f"ish-conformance-context-db-{uuid.uuid4()}"
            directory.mkdir(parents=True, exist_ok=True)
            temp_guards.append(TempDirGuard(directory))
            persistence = _handle_of(invoke("persistence.create", {"path": str(directory / "context.sqlite3"), "mode": "DiskSync"}))
            first = _handle_of(invoke("context.create", {"persistence_handle": persistence, "namespace": "conformance-context-user-a"}))
            second = _handle_of(invoke("context.create", {"persistence_handle": persistence, "namespace": "conformance-context-user-a"}))
            invoke("context.set", {"handle": first, "key": "profile", "value": {"scope": "user", "theme": "dark"}})
            invoke("context.set", {"handle": second, "key": "locale", "value": "en-US"})
            reopened = _handle_of(invoke("context.create", {"persistence_handle": persistence, "namespace": "conformance-context-user-a"}))
            isolated = _handle_of(invoke("context.create", {"persistence_handle": persistence, "namespace": "conformance-context-user-b"}))
            isolated_exists = _at(invoke("context.has", {"handle": isolated, "key": "profile"}), "exists")
            durable_state_results = {
                "context_reopened_value": _at(invoke("context.get", {"handle": reopened, "key": "profile"}), "entry", "value"),
                "context_namespace_isolated": not (isolated_exists if isinstance(isolated_exists, bool) else False),
                "context_multi_handle_shared_entries": _at(invoke("context.get", {"handle": first, "key": "locale"}), "entry", "value") == "en-US"
                and _at(invoke("context.get", {"handle": second, "key": "profile"}), "entry", "value", "theme") == "dark",
            }
            for handle in [first, second, reopened, isolated, persistence]:
                invoke("handle.close", {"handle": handle})

    # ---- python_case_2: run_case, from context_document through data_plane_tables (main.rs 4030-5618) ----
    import base64 as c2_base64
    import json as c2_json
    import math as c2_math
    import os as c2_os
    import time as c2_time
    from pathlib import Path as C2Path

    # serde_json Value indexing: a missing key / index / non-container is Null.
    def c2_get(value, *path):
        for key in path:
            if isinstance(key, int) and isinstance(value, list):
                value = value[key] if 0 <= key < len(value) else None
            elif isinstance(key, str) and isinstance(value, dict):
                value = value.get(key)
            else:
                return None
        return value

    # .as_str().unwrap_or_default()
    def c2_str(value):
        return value if isinstance(value, str) else ""

    # .as_str() (None when not a string)
    def c2_str_opt(value):
        return value if isinstance(value, str) else None

    # .as_array().cloned().unwrap_or_default()
    def c2_arr(value):
        return list(value) if isinstance(value, list) else []

    # .as_i64()
    def c2_i64(value):
        return value if isinstance(value, int) and not isinstance(value, bool) else None

    # .as_u64()
    def c2_u64(value):
        return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else None

    # invoke(..).is_err()
    def c2_is_err(operation, payload):
        try:
            invoke(operation, payload)
            return False
        except InvokeError:
            return True

    # invoke(..).err().map(|e| e.message)
    def c2_err_message(operation, payload):
        try:
            invoke(operation, payload)
            return None
        except InvokeError as error:
            return error.message

    # serde_json::from_str(..).unwrap_or(Value::Null)
    def c2_parse(text):
        try:
            return c2_json.loads(text)
        except ValueError:
            return None

    # Vec<u8> of a JSON byte array (filter_map as_u64 as u8), then String::from_utf8(..).unwrap_or_default()
    def c2_utf8(value):
        raw = bytearray(n & 0xFF for n in c2_arr(value) if c2_u64(n) is not None)
        try:
            return bytes(raw).decode("utf-8")
        except UnicodeDecodeError:
            return ""

    # json!(..).to_string()
    def c2_dumps(value):
        return c2_json.dumps(value, separators=(",", ":"), ensure_ascii=False)

    document_results = None
    if test_case.get("context_document") is True:
        raw_storage_dir = env_str("ISH_CONFORMANCE_STORAGE_DIR")
        storage_dir = c2_get(invoke("context.storage.create", {"storage_dir": raw_storage_dir}), "path")
        storage_dir = storage_dir if isinstance(storage_dir, str) else raw_storage_dir
        dc_h = c2_str(c2_get(invoke("context.create", {}), "handle"))
        document_source = "# Ledger Manual\n\nThe quartz ledger uses a rotating cipher.\nAster protocol differs from the quartz ledger.\n"
        invoke("context.set", {"handle": dc_h, "key": "manual", "value": document_source})
        queries = [{"label": "Quartz", "query": "quartz"}, {"label": "Aster", "query": "aster"}]
        search = c2_get(invoke(
            "context.document.search",
            {"handle": dc_h, "key": "manual", "query": "quartz rotating cipher", "limit": 2},
        ), "output")
        read = c2_get(invoke(
            "context.document.read",
            {"handle": dc_h, "key": "manual", "start_line": 4, "end_line": 4, "full": False},
        ), "output")
        sections = c2_get(invoke("context.sections", {"handle": dc_h, "key": "manual"}), "output")
        section = c2_get(invoke(
            "context.section",
            {"handle": dc_h, "key": "manual", "heading": "Ledger Manual"},
        ), "output")
        invoke(
            "context.set",
            {"handle": dc_h, "key": "json-config", "value": {"service": {"name": "ledger", "port": 8123}}},
        )
        lines = c2_get(invoke(
            "context.read_lines",
            {"handle": dc_h, "key": "manual", "start_line": 3, "end_line": 4},
        ), "slice")
        # (`bytes` in the Rust runner; renamed so the builtin is not shadowed in run_case)
        bytes_ = c2_get(invoke(
            "context.read_bytes",
            {"handle": dc_h, "key": "manual", "offset": 0, "limit": 18},
        ), "slice")
        formatted_slice = c2_get(invoke(
            "context.read_formatted",
            {"handle": dc_h, "key": "manual", "start_line": 3, "end_line": 4},
        ), "output")
        formatted_search = c2_get(invoke(
            "context.search_formatted",
            {"handle": dc_h, "key": "manual", "query": "Aster", "use_regex": False, "max_matches": 1},
        ), "output")
        grep = c2_get(invoke(
            "context.grep",
            {"handle": dc_h, "key": "manual", "pattern": "quartz|Aster", "context_lines": 0, "max_matches": 1},
        ), "matches")
        project = c2_get(invoke(
            "context.project",
            {"handle": dc_h, "key": "json-config", "path": "service.name"},
        ), "output")

        patch_rev = c2_get(invoke(
            "context.patch",
            {"handle": dc_h, "key": "json-config", "path": "service.name", "content": "catalog", "author": "system", "expected_rev": 1},
        ), "revision")
        invoke("context.set", {"handle": dc_h, "key": "editable", "value": "alpha\nbeta\n"})
        append_rev = c2_get(invoke(
            "context.append",
            {"handle": dc_h, "key": "editable", "content": "gamma\n", "author": "auditor", "expected_rev": 1},
        ), "revision")
        replace_rev = c2_get(invoke(
            "context.replace_lines",
            {"handle": dc_h, "key": "editable", "start_line": 2, "end_line": 2, "replacement": "BETA", "author": "auditor", "expected_rev": 2},
        ), "revision")
        invoke(
            "context.file.write",
            {"storage_dir": storage_dir, "filename": "notes.txt", "content": "shared storage note\n"},
        )
        ctx_tools = c2_arr(c2_get(invoke(
            "context.agent_tools",
            {"handle": dc_h, "agent_name": "conformance", "default_key": "manual", "storage_dir": storage_dir},
        ), "tools"))
        bb_tool = next((t for t in ctx_tools if c2_get(t, "name") == "blackboard"), None)
        if bb_tool is None:
            raise InvokeError("Context initialization omitted the Rust Blackboard tool")
        bb_base = c2_get(bb_tool, "base_payload")
        bb_write = dict(bb_base) if isinstance(bb_base, dict) else {}
        bb_write["action"] = "write"
        bb_write["key"] = "blackboard-note"
        bb_write["content"] = "shared working note"
        bb_operation = c2_get(bb_tool, "operation")
        bb_operation = bb_operation if isinstance(bb_operation, str) else "context.blackboard"
        invoke(bb_operation, bb_write)
        bb_read_pl = dict(bb_base) if isinstance(bb_base, dict) else {}
        bb_read_pl["action"] = "read"
        bb_read_pl["key"] = "blackboard-note"
        bb_field = c2_get(bb_tool, "result_text_field")
        bb_read = c2_get(invoke(bb_operation, bb_read_pl), bb_field if isinstance(bb_field, str) else "output")

        invoke("context.set", {"handle": dc_h, "key": "revision-conflict", "value": "initial"})
        conflict_message = c2_err_message(
            "context.set",
            {"handle": dc_h, "key": "revision-conflict", "value": "stale", "expected_rev": 0},
        )
        conflict_detected = conflict_message is not None and "Conflict on key" in conflict_message

        patched_project = c2_get(invoke(
            "context.project",
            {"handle": dc_h, "key": "json-config", "path": "service.name"},
        ), "output")
        edited_text = c2_get(invoke("context.get", {"handle": dc_h, "key": "editable"}), "entry", "value")
        storage_file_content = c2_get(invoke(
            "context.file.read",
            {"storage_dir": storage_dir, "filename": "notes.txt"},
        ), "content")
        ctx_tool_names = [c2_get(t, "name") for t in ctx_tools]

        invoke("context.set", {"handle": dc_h, "key": "default-lines", "value": "alpha\nbeta\n"})
        default_replace_rev = c2_u64(c2_get(invoke(
            "context.replace_lines",
            {"handle": dc_h, "key": "default-lines", "start_line": 2, "end_line": 2, "replacement": "BETA", "author": "system"},
        ), "revision"))
        invoke("context.set", {"handle": dc_h, "key": "default-json", "value": {"service": {"name": "before"}}})
        default_patch_rev = c2_u64(c2_get(invoke(
            "context.patch",
            {"handle": dc_h, "key": "default-json", "path": "service.name", "content": "after", "author": "system"},
        ), "revision"))
        invoke(
            "context.set",
            {"handle": dc_h, "key": "explicit-default-json", "value": {"service": {"name": "before"}}},
        )
        explicit_default_patch_rev = c2_u64(c2_get(invoke(
            "context.patch",
            {"handle": dc_h, "key": "explicit-default-json", "path": "service.name", "content": "after", "author": "system"},
        ), "revision"))
        def_lines_val = c2_get(invoke("context.get", {"handle": dc_h, "key": "default-lines"}), "entry", "value")
        def_json_val = c2_get(invoke("context.get", {"handle": dc_h, "key": "default-json"}), "entry", "value")
        exp_json_val = c2_get(invoke("context.get", {"handle": dc_h, "key": "explicit-default-json"}), "entry", "value")
        default_overloads_match_explicit = {
            "document_search": c2_get(invoke("context.document.search", {"handle": dc_h, "key": "manual", "query": "quartz rotating cipher", "limit": 6}), "output") == c2_get(invoke("context.document.search", {"handle": dc_h, "key": "manual", "query": "quartz rotating cipher", "limit": 6}), "output"),
            "document_read": c2_get(invoke("context.document.read", {"handle": dc_h, "key": "manual", "start_line": 1, "full": False}), "output") == c2_get(invoke("context.document.read", {"handle": dc_h, "key": "manual", "start_line": 1, "full": False}), "output"),
            "document_compare": c2_get(invoke("context.document.compare", {"handle": dc_h, "key": "manual", "queries": queries, "limit_each": 1}), "output") == c2_get(invoke("context.document.compare", {"handle": dc_h, "key": "manual", "queries": queries, "limit_each": 1}), "output"),
            "grep": c2_get(invoke("context.grep", {"handle": dc_h, "key": "manual", "pattern": "quartz|Aster", "context_lines": 2, "max_matches": 20}), "matches") == c2_get(invoke("context.grep", {"handle": dc_h, "key": "manual", "pattern": "quartz|Aster", "context_lines": 2, "max_matches": 20}), "matches"),
            "replace_lines": default_replace_rev == 2 and def_lines_val == "alpha\nBETA",
            "patch": default_patch_rev == explicit_default_patch_rev and default_patch_rev == 2 and def_json_val == exp_json_val,
            "section": c2_get(invoke("context.section", {"handle": dc_h, "key": "manual", "heading": ""}), "output") == c2_get(invoke("context.section", {"handle": dc_h, "key": "manual", "heading": ""}), "output"),
        }

        def err_or_null(op, pl):
            return c2_err_message(op, pl)

        negative_limit_errors = {
            "read_lines": err_or_null("context.read_lines", {"handle": dc_h, "key": "manual", "start_line": -1, "end_line": 1}),
            "read_bytes": err_or_null("context.read_bytes", {"handle": dc_h, "key": "manual", "offset": 0, "limit": -1}),
            "grep": err_or_null("context.grep", {"handle": dc_h, "key": "manual", "pattern": "quartz", "context_lines": -1}),
            "search_formatted": err_or_null("context.search_formatted", {"handle": dc_h, "key": "manual", "query": "quartz", "use_regex": False, "max_matches": -1}),
            "document_search": err_or_null("context.document.search", {"handle": dc_h, "key": "manual", "query": "quartz", "limit": -1}),
            "document_compare": err_or_null("context.document.compare", {"handle": dc_h, "key": "manual", "queries": queries, "limit_each": -1}),
            "document_read": err_or_null("context.document.read", {"handle": dc_h, "key": "manual", "start_line": -1, "full": False}),
            "section": err_or_null("context.section", {"handle": dc_h, "key": "manual", "heading": "Ledger Manual", "max_depth": -1}),
        }
        list_formatted = c2_get(invoke("context.list_formatted", {"handle": dc_h}), "output")
        invoke("handle.close", {"handle": dc_h})

        document_results = {
            "search": search,
            "read": read,
            "sections": sections,
            "section": section,
            "lines": lines,
            "bytes": bytes_,
            "formatted_slice": formatted_slice,
            "formatted_search": formatted_search,
            "grep": grep,
            "list_formatted": list_formatted,
            "project": project,
            "patch_revision": patch_rev,
            "patched_project": patched_project,
            "append_revision": append_rev,
            "replace_revision": replace_rev,
            "edited_text": edited_text,
            "storage_file_content": storage_file_content,
            "context_tool_names": ctx_tool_names,
            "blackboard_read": bb_read,
            "revision_conflict_detected": conflict_detected,
            "default_overloads_match_explicit": default_overloads_match_explicit,
            "negative_limit_errors": negative_limit_errors,
        }

    sandbox_kernel_isolation_results = None
    if test_case.get("kernel_isolation") is True:
        sb_h = c2_str(c2_get(invoke("sandbox.create", {"root_dir": "."}), "handle"))
        backend = invoke("sandbox.create", {"root_dir": "."})
        backend_name = c2_str_opt(c2_get(backend, "kernel_isolation_backend"))
        invoke("handle.close", {"handle": c2_get(backend, "handle")})
        try:
            res = invoke(
                "sandbox.process.execute",
                {
                    "handle": sb_h,
                    "command": "printf 'kernel-parity-ok'",
                    "timeout_ms": 5000,
                    "kernel_isolation": True,
                    "network": False,
                    "process_sandbox": False,
                },
            )
            safe_outcome = (
                backend_name is not None
                and c2_str_opt(c2_get(res, "isolation_backend")) == backend_name
                and c2_i64(c2_get(res, "exit_code")) == 0
                and c2_get(res, "timed_out") is False
                and "kernel-parity-ok" in c2_str(c2_get(res, "stdout"))
            )
        except InvokeError as err:
            safe_outcome = (
                backend_name is None
                and "Kernel isolation is unavailable; refusing to run unrestricted." in err.message
            )
        invoke("handle.close", {"handle": sb_h})
        if not safe_outcome:
            raise InvokeError("kernel isolation did not execute or fail closed")
        sandbox_kernel_isolation_results = {"safe_outcome_verified": True}

    sandbox_web_results = None
    if test_case.get("sandbox_web") is True:
        sb_h = c2_str(c2_get(invoke("sandbox.create", {"root_dir": "."}), "handle"))
        fs_tools = c2_arr(c2_get(invoke("sandbox.tools", {}), "tools"))
        web_tools = c2_arr(c2_get(invoke("web.tools", {}), "tools"))
        file_url_err = c2_get(invoke(
            "web.fetch_page",
            {"url": "file:///tmp/blocked", "max_chars": 64},
        ), "output")
        wasi = invoke(
            "sandbox.wasm.execute",
            {
                "module_b64": "AGFzbQEAAAABBAFgAAADAgEABwoBBl9zdGFydAAACgQBAgAL",
                "args": [],
                "env": {},
                "stdin_b64": "",
            },
        )

        def c2_b64_len(text):
            try:
                return len(c2_base64.b64decode(c2_str(text), validate=True))
            except ValueError:
                return 0

        stdout_len = c2_b64_len(c2_get(wasi, "stdout_b64"))
        stderr_len = c2_b64_len(c2_get(wasi, "stderr_b64"))

        domain_allowed = c2_get(invoke(
            "security.check_domain",
            {"url": "https://api.example.com/v1", "allowed_domains": ["*.example.com"]},
        ), "allowed")
        domain_blocked = c2_get(invoke(
            "security.check_domain",
            {"url": "https://blocked.test/v1", "allowed_domains": ["*.example.com"]},
        ), "allowed")
        domain_default = c2_get(invoke(
            "security.check_domain",
            {"url": "https://any.test/v1", "allowed_domains": [], "default_allow": True},
        ), "allowed")

        b_dir = C2Path(unique_temp_dir("ish-conformance-sandbox-"))
        b_h = c2_str(c2_get(invoke("sandbox.create", {"root_dir": str(b_dir)}), "handle"))
        invoke("sandbox.write_file", {"handle": b_h, "path": "bounds.txt", "content": "first\nsecond\n"})
        zero_limit = c2_str(c2_get(invoke(
            "sandbox.read_file",
            {"handle": b_h, "path": "bounds.txt", "offset": 1, "limit": 0},
        ), "output"))
        offset_only = c2_str(c2_get(invoke(
            "sandbox.read_file",
            {"handle": b_h, "path": "bounds.txt", "offset": 2},
        ), "output"))
        limit_only = c2_str(c2_get(invoke(
            "sandbox.read_file",
            {"handle": b_h, "path": "bounds.txt", "offset": 1, "limit": 1},
        ), "output"))
        invoke("sandbox.write_file", {"handle": b_h, "path": "nonempty/child.txt", "content": "payload\n"})
        nonrec_del = c2_str(c2_get(invoke(
            "sandbox.delete",
            {"handle": b_h, "path": "nonempty", "recursive": False},
        ), "output"))
        rec_del = c2_str(c2_get(invoke(
            "sandbox.delete",
            {"handle": b_h, "path": "nonempty", "recursive": True},
        ), "output"))
        delete_tool = next((t for t in fs_tools if c2_get(t, "name") == "delete"), None)
        tool_rec_default = c2_get(delete_tool, "base_payload", "recursive") is True
        invoke(
            "sandbox.write_file",
            {"handle": b_h, "path": "tool-default-delete/child.txt", "content": "payload\n"},
        )
        tool_del_out = c2_str(c2_get(invoke(
            "sandbox.delete",
            {"handle": b_h, "path": "tool-default-delete", "recursive": tool_rec_default},
        ), "output"))
        neg_read_rejected = c2_is_err(
            "sandbox.read_file",
            {"handle": b_h, "path": "bounds.txt", "offset": 1, "limit": -1},
        )
        zero_timeout_message = c2_err_message(
            "sandbox.process.execute",
            {"handle": b_h, "command": "true", "timeout_ms": 0},
        )
        zero_timeout_rejected = (
            zero_timeout_message is not None
            and "timeout must be greater than zero" in zero_timeout_message.lower()
        )
        invalid_proc_opt_rejected = c2_is_err(
            "sandbox.process.execute",
            {"handle": b_h, "command": "true", "timeout_ms": 30000, "cpu_time_seconds": -1},
        )

        write_out = c2_str(c2_get(invoke(
            "sandbox.write_file",
            {"handle": b_h, "path": "operations/docs/readme.txt", "content": "alpha beta\nsecond line\n"},
        ), "output"))
        edit_out = c2_str(c2_get(invoke(
            "sandbox.edit_file",
            {"handle": b_h, "path": "operations/docs/readme.txt", "target": "alpha", "replacement": "gamma"},
        ), "output"))
        edited_content = c2_str(c2_get(invoke(
            "sandbox.read_file",
            {"handle": b_h, "path": "operations/docs/readme.txt", "offset": 1, "limit": 200},
        ), "output"))
        listing = c2_str(c2_get(invoke("sandbox.ls", {"handle": b_h, "path": "operations/docs"}), "output"))
        glob_res = c2_str(c2_get(invoke(
            "sandbox.glob",
            {"handle": b_h, "pattern": "*.txt", "path": "operations/docs"},
        ), "output"))
        grep_res = c2_str(c2_get(invoke(
            "sandbox.grep",
            {"handle": b_h, "query": "gamma", "path": "operations/docs", "case_sensitive": True},
        ), "output"))
        proc_res = invoke(
            "sandbox.process.execute",
            {"handle": b_h, "command": "printf sandbox-process-ok", "timeout_ms": 5000},
        )
        proc_sb_res = invoke(
            "sandbox.process.execute",
            {"handle": b_h, "command": "printf sandbox-mode-parity-ok", "timeout_ms": 5000, "process_sandbox": True},
        )
        invoke("handle.close", {"handle": b_h})
        temp_guards.append(TempDirGuard(b_dir))
        invoke("handle.close", {"handle": sb_h})

        sandbox_web_results = {
            "filesystem_tool_names": [c2_get(t, "name") for t in fs_tools],
            "web_tool_names": [c2_get(t, "name") for t in web_tools],
            "file_url_error": file_url_err,
            "wasi_execution": {
                "exit_code_zero": c2_i64(c2_get(wasi, "exit_code")) == 0,
                "timed_out_false": c2_get(wasi, "timed_out") is False,
                "output_truncated_false": c2_get(wasi, "output_truncated") is False,
                "stdout_bytes": stdout_len,
                "stderr_bytes": stderr_len,
            },
            "network_domain_checks": {
                "allowed_subdomain": domain_allowed,
                "blocked_domain": domain_blocked,
                "default_allow": domain_default,
            },
            "filesystem_boundaries": {
                "zero_limit_empty": zero_limit == "(empty file)",
                "read_offset_only_uses_default_limit": "second" in offset_only and "first" not in offset_only,
                "read_limit_only_uses_default_offset": "first" in limit_only and "second" not in limit_only,
                "default_delete_is_nonrecursive": nonrec_del.startswith("Error deleting"),
                "explicit_recursive_delete_succeeds": rec_del.startswith("Successfully deleted"),
                "filesystem_tool_recursive_default_succeeds": tool_rec_default and tool_del_out.startswith("Successfully deleted"),
                "negative_read_limit_rejected": neg_read_rejected,
                "zero_timeout_rejected": zero_timeout_rejected,
                "invalid_process_option_rejected": invalid_proc_opt_rejected,
            },
            "filesystem_operations": {
                "write_success": write_out.startswith("Successfully wrote"),
                "edit_success": edit_out.startswith("Successfully edited"),
                "edited_content_visible": "1: gamma beta" in edited_content,
                "listing_contains_file": "readme.txt" in listing,
                "glob_contains_file": "operations/docs/readme.txt" in glob_res,
                "grep_contains_line": "operations/docs/readme.txt:1: gamma beta" in grep_res,
                "process_exit_zero": c2_get(proc_res, "stdout") == "sandbox-process-ok" and c2_i64(c2_get(proc_res, "exit_code")) == 0 and c2_get(proc_res, "timed_out") is False,
                "process_sandbox_exit_zero": c2_get(proc_sb_res, "stdout") == "sandbox-mode-parity-ok" and c2_i64(c2_get(proc_sb_res, "exit_code")) == 0 and c2_get(proc_sb_res, "timed_out") is False,
            },
        }

    protocol_results = None
    if test_case.get("protocol_adapters") is True:
        server_cfg = {
            "server_name": "conformance",
            "server_version": "1.0.0",
            "tools": [{
                "name": "increment",
                "description": "Increment a value",
                "inputSchema": {"type": "object", "properties": {"value": {"type": "integer"}}, "required": ["value"]},
            }],
        }
        listed = invoke(
            "mcp.server.dispatch",
            {
                "request": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
                "server_name": "conformance",
                "server_version": "1.0.0",
                "tools": server_cfg["tools"],
                "resources": [],
                "resource_templates": [],
                "prompts": [],
            },
        )
        tc_act = invoke(
            "mcp.server.dispatch",
            {
                "request": {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "increment", "arguments": {"value": 4}}},
                "server_name": "conformance",
                "server_version": "1.0.0",
                "tools": server_cfg["tools"],
                "resources": [],
                "resource_templates": [],
                "prompts": [],
            },
        )
        val = c2_i64(c2_get(tc_act, "arguments", "value"))
        val = 0 if val is None else val
        tc_resp = invoke(
            "mcp.server.complete_tool",
            {
                "id": c2_get(tc_act, "id"),
                "tool_value": f"incremented:{val + 1}",
                "is_error": False,
                "modern": c2_get(tc_act, "modern"),
                "server_name": "conformance",
                "server_version": "1.0.0",
            },
        )
        tc_error = invoke(
            "mcp.server.complete_tool",
            {
                "id": 3,
                "tool_error": {"kind": "execution", "message": "fixture failed"},
                "modern": True,
                "server_name": "conformance",
                "server_version": "1.0.0",
            },
        )

        a2a_h = c2_str(c2_get(invoke("a2a.create", {}), "handle"))
        invoke("a2a.endpoint.register", {"handle": a2a_h, "name": "worker"})
        a2a_msg = c2_get(invoke(
            "a2a.message.create",
            {"handle": a2a_h, "sender": "client", "recipient": "worker", "action": "delegate", "payload": {"task": "review"}},
        ), "message")
        route = invoke("a2a.message.route", {"handle": a2a_h, "message": a2a_msg})
        if c2_get(route, "status") != "dispatched":
            raise InvokeError("A2A Rust route rejected registered recipient")
        missing_msg = c2_get(invoke(
            "a2a.message.create",
            {"handle": a2a_h, "sender": "client", "recipient": "missing", "action": "delegate", "payload": {}},
        ), "message")
        missing_route = invoke("a2a.message.route", {"handle": a2a_h, "message": missing_msg})
        a2a_unknown_recipient_rejected = False
        if c2_get(missing_route, "status") == "unknown_recipient":
            missing_history = c2_get(invoke("a2a.history", {"handle": a2a_h}), "messages")
            a2a_unknown_recipient_rejected = isinstance(missing_history, list) and len(missing_history) == 1
        a2a_answer = f"received: {c2_str(c2_get(a2a_msg, 'payload', 'task'))}"
        a2a_send_response = {"status": c2_get(route, "status"), "result": a2a_answer}
        a2a_hist_len = len(c2_arr(c2_get(invoke("a2a.history", {"handle": a2a_h}), "messages")))
        invoke("handle.close", {"handle": a2a_h})

        lim_h = c2_str(c2_get(invoke("a2a.create", {"max_messages": 1}), "handle"))
        for t in ["first", "second"]:
            m = c2_get(invoke(
                "a2a.message.create",
                {"handle": lim_h, "sender": "client", "recipient": "worker", "action": "delegate", "payload": {"task": t}},
            ), "message")
            invoke("a2a.message.append", {"handle": lim_h, "message": m})
        lim_hist = c2_arr(c2_get(invoke("a2a.history", {"handle": lim_h}), "messages"))
        a2a_single_cap = len(lim_hist) == 1 and c2_get(lim_hist[0], "payload", "task") == "second"
        invoke("handle.close", {"handle": lim_h})

        acp_h = c2_str(c2_get(invoke("acp.create", {}), "handle"))
        invoke("acp.handle_rpc", {"handle": acp_h, "request": "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"initialize\"}"})
        acp_created = invoke(
            "acp.handle_rpc",
            {"handle": acp_h, "request": "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"session/create\"}"},
        )
        sid = c2_str(c2_get(acp_created, "response", "result", "sessionId"))
        acp_prompted = invoke(
            "acp.handle_rpc",
            {"handle": acp_h, "request": c2_dumps({"jsonrpc": "2.0", "id": 5, "method": "session/prompt", "params": {"sessionId": sid, "prompt": "check build"}})},
        )
        acp_answer = f"handled: {c2_str(c2_get(acp_prompted, 'prompt'))}"
        acp_turn = invoke("acp.complete_turn", {"handle": acp_h, "id": c2_get(acp_prompted, "id"), "session_id": sid, "response": acp_answer})
        acp_turn_result = c2_get(acp_turn, "result")
        acp_status = c2_get(invoke("acp.session_status", {"handle": acp_h, "session_id": sid}), "status")
        invoke("handle.close", {"handle": acp_h})

        for et, d in [("thought", "Analyzing"), ("token", "ok")]:
            invoke("agui.event.validate", {"event_type": et, "data": d, "timestamp": now_secs()})

        transport_cmd = c2_json.loads(env_str("ISH_CONFORMANCE_MCP_SERVER_COMMAND"))
        st_h = c2_str(c2_get(invoke("mcp.transport.start_stdio", {"command": transport_cmd, "timeout": 5}), "handle"))
        st_pong = c2_get(invoke(
            "mcp.transport.call",
            {"handle": st_h, "action": "request", "params": {"method": "ping", "params": {}}},
        ), "result")
        st_tools = c2_arr(c2_get(invoke(
            "mcp.transport.call",
            {"handle": st_h, "action": "list_tools", "params": {}},
        ), "tools"))
        st_res = c2_get(invoke(
            "mcp.transport.call",
            {"handle": st_h, "action": "call_tool", "params": {"name": "echo", "arguments": {"value": 7}}},
        ), "text")
        invoke(
            "mcp.transport.notify",
            {"handle": st_h, "method": "notifications/progress", "params": {"token": "step-1"}},
        )
        notif_path = env_str("ISH_CONFORMANCE_MCP_NOTIFY_MARKER")
        notif_val = None
        for _ in range(100):
            if C2Path(notif_path).exists():
                try:
                    with open(notif_path, encoding="utf-8") as marker:
                        notif_val = c2_parse(marker.read())
                except (OSError, UnicodeDecodeError):
                    pass
                break
            c2_time.sleep(0.01)
        invoke("mcp.transport.close", {"handle": st_h})
        st_closed_rej = c2_is_err(
            "mcp.transport.call",
            {"handle": st_h, "action": "list_tools", "params": {}},
        )

        http_h = c2_str(c2_get(invoke(
            "mcp.transport.start_http",
            {"url": f"{mock_url}/mcp", "headers": {"X-ISH-Conformance": "mcp-http"}, "timeout": 5},
        ), "handle"))
        ht_pong = c2_get(invoke(
            "mcp.transport.call",
            {"handle": http_h, "action": "request", "params": {"method": "ping", "params": {}}},
        ), "result")
        ht_tools = c2_arr(c2_get(invoke(
            "mcp.transport.call",
            {"handle": http_h, "action": "list_tools", "params": {}},
        ), "tools"))
        ht_res = c2_get(invoke(
            "mcp.transport.call",
            {"handle": http_h, "action": "call_tool", "params": {"name": "echo", "arguments": {"value": 9}}},
        ), "text")
        invoke(
            "mcp.transport.notify",
            {"handle": http_h, "method": "notifications/progress", "params": {"token": "http-step-1"}},
        )
        ht_after = c2_get(invoke(
            "mcp.transport.call",
            {"handle": http_h, "action": "request", "params": {"method": "ping", "params": {}}},
        ), "result")
        invoke("mcp.transport.close", {"handle": http_h})
        ht_closed_rej = c2_is_err(
            "mcp.transport.call",
            {"handle": http_h, "action": "request", "params": {"method": "ping", "params": {}}},
        )

        listed_tool_names = [c2_get(t, "name") for t in c2_arr(c2_get(listed, "response", "result", "tools"))]
        ht_notifications = c2_get(ht_after, "notifications")

        protocol_results = {
            "mcp_tool_names": listed_tool_names,
            "mcp_tool_result": c2_get(tc_resp, "result", "content", 0, "text"),
            "mcp_tool_error": c2_get(tc_error, "result", "content", 0, "text"),
            "a2a_answer": a2a_answer,
            "a2a_send_response": a2a_send_response,
            "a2a_history_count": a2a_hist_len,
            "a2a_unknown_recipient_rejected": a2a_unknown_recipient_rejected,
            "a2a_single_capacity_override_enforced": a2a_single_cap,
            "acp_answer": acp_answer,
            "acp_turn_result": {"keys": sorted(acp_turn_result) if isinstance(acp_turn_result, dict) else [],
                                "session_id_echoed": c2_get(acp_turn_result, "sessionId") == sid},
            "acp_status": acp_status,
            "agui_events": [["thought", "Analyzing"], ["token", "ok"]],
            "mcp_transport": {
                "generic_request_pong": c2_get(st_pong, "pong") is True,
                "tool_names": [c2_get(t, "name") for t in st_tools],
                "tool_result": st_res,
                "notification_received": notif_val,
                "closed_operation_rejected": st_closed_rej,
            },
            "mcp_http_transport": {
                "generic_request_pong": c2_get(ht_pong, "pong") is True,
                "custom_header_forwarded": c2_get(ht_pong, "customHeaderReceived") is True,
                "tool_names": [c2_get(t, "name") for t in ht_tools],
                "tool_result": ht_res,
                "notification_received": ht_notifications[-1] if isinstance(ht_notifications, list) and ht_notifications else None,
                "closed_operation_rejected": ht_closed_rej,
            },
        }
        protocol_results.update(protocol_host_probes())

    protocol_event_probes = None
    if test_case.get("id") == "protocol_event_wire_state_boundaries" or test_case.get("protocol_event_wire_state_probes") is True:
        ev_h = c2_str(c2_get(invoke("events.create", {}), "handle"))
        sub = c2_str(c2_get(invoke("events.subscribe", {"handle": ev_h, "pattern": "task.*"}), "subscription"))
        invoke(
            "events.publish_batch",
            {
                "handle": ev_h,
                "source": "conformance",
                "events": [
                    {"topic": "task.first", "payload": {"mark": "first"}},
                    {"topic": "other", "payload": {"mark": "other"}},
                    {"topic": "task.second", "payload": {"mark": "second"}},
                ],
            },
        )
        polled = invoke("events.poll", {"subscription": sub, "limit": 10})
        unsubscribed = c2_get(invoke("events.unsubscribe", {"subscription": sub}), "unsubscribed")
        invoke("events.publish", {"handle": ev_h, "topic": "task.after", "payload": {"n": 4}})
        mb_h = c2_str(c2_get(invoke(
            "events.mailbox.create",
            {"max_queue_messages": 2, "overflow_policy": "DropOldest", "tenant_id": "conformance-probe"},
        ), "handle"))
        for v in ["first", "second", "third"]:
            invoke("events.mailbox.send", {"handle": mb_h, "topic": "probe", "payload": {"value": v}})
        survivors = []
        for _ in range(2):
            pop = invoke("events.mailbox.pop", {"handle": mb_h})
            raw_payload = c2_get(pop, "message", "payload")
            p = c2_parse(raw_payload if isinstance(raw_payload, str) else "{}")
            survivors.append(c2_get(p, "value"))
        gaps = c2_arr(c2_get(invoke("events.mailbox.delivery_gaps", {"handle": mb_h}), "delivery_gaps"))
        mcp_def = invoke("mcp.client.request", {"id": 1, "method": "tools/list", "params": {}})
        mcp_ovr = invoke(
            "mcp.client.request",
            {"id": "x", "method": "tools/list", "params": {}, "protocol_version": "2026-07-28", "client_name": "case-client", "client_version": "2"},
        )
        acp_h = c2_str(c2_get(invoke("acp.create", {}), "handle"))
        acp_c = invoke(
            "acp.handle_rpc",
            {"handle": acp_h, "request": "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\"}"},
        )
        sid = c2_str(c2_get(acp_c, "session_id"))
        ready = c2_get(invoke("acp.session_status", {"handle": acp_h, "session_id": sid}), "status")
        invoke(
            "acp.handle_rpc",
            {"handle": acp_h, "request": c2_dumps({"jsonrpc": "2.0", "id": 2, "method": "session/cancel", "params": {"sessionId": sid}})},
        )
        cancelled = c2_get(invoke("acp.session_status", {"handle": acp_h, "session_id": sid}), "status")
        invalid_acp = c2_get(invoke("acp.handle_rpc", {"handle": acp_h, "request": "{}"}), "response")

        a2a_h = c2_str(c2_get(invoke("a2a.create", {"max_messages": 2}), "handle"))
        for v in ["first", "second", "third"]:
            msg = c2_get(invoke(
                "a2a.message.create",
                {"handle": a2a_h, "sender": "a", "recipient": "b", "action": "query", "payload": {"value": v}, "correlation_id": "group"},
            ), "message")
            invoke("a2a.message.append", {"handle": a2a_h, "message": msg})
        a2a_hist = c2_arr(c2_get(invoke("a2a.history", {"handle": a2a_h, "correlation_id": "group"}), "messages"))
        agui_sse = c2_get(invoke(
            "agui.event.sse",
            {"event_type": "token", "data": {"text": "λ"}, "timestamp": 1.5},
        ), "sse")
        agui_timestamp = c2_get(invoke(
            "agui.event.validate",
            {"event_type": "token", "data": "default timestamp"},
        ), "timestamp")
        agui_default_timestamp = (
            isinstance(agui_timestamp, (int, float))
            and not isinstance(agui_timestamp, bool)
            and c2_math.isfinite(agui_timestamp)
            and agui_timestamp > 0.0
        )
        unicode_req = invoke(
            "mcp.client.request",
            {"id": 1, "method": "tools/call", "params": {"value": "λ/雪", "nested": {"ok": True}}},
        )

        polled_msgs = c2_arr(c2_get(polled, "messages"))
        parsed_marks = [c2_get(c2_parse(e if isinstance(e, str) else "{}"), "mark") for e in polled_msgs]
        excludes_other = all(m != "other" for m in parsed_marks)
        retained_vals = [c2_get(item, "payload", "value") for item in a2a_hist]

        protocol_event_probes = {
            "event_order": parsed_marks,
            "event_filter_excludes_other_topic": excludes_other,
            "event_unsubscribe": unsubscribed,
            "event_negative_limit_rejected": c2_is_err("events.poll", {"subscription": sub, "limit": -1}),
            "mailbox_survivors": survivors,
            "mailbox_gap_sequence": c2_get(gaps[0], "first_missing_sequence") if gaps else None,
            "mcp_default_version": c2_get(mcp_def, "params", "_meta", "io.modelcontextprotocol/protocolVersion"),
            "mcp_override_client": c2_get(mcp_ovr, "params", "_meta", "io.modelcontextprotocol/clientInfo", "name"),
            "mcp_id_mismatch_rejected": c2_is_err("mcp.client.result", {"response": {"jsonrpc": "2.0", "id": 2, "result": {}}, "expected_id": 1}),
            "acp_statuses": [ready, cancelled],
            "acp_invalid_request_code": c2_get(invalid_acp, "error", "code"),
            "a2a_retained_payload_order": retained_vals,
            "a2a_correlation_count": len(a2a_hist),
            "a2a_fractional_limit_rejected": c2_is_err("a2a.history", {"handle": a2a_h, "limit": 1.5}),
            "agui_sse": agui_sse,
            "agui_default_timestamp_is_valid": agui_default_timestamp,
            "agui_invalid_event_rejected": c2_is_err("agui.event.validate", {"event_type": "unsupported", "data": {}, "timestamp": 1.5}),
            "json_roundtrip_unicode": c2_get(unicode_req, "params", "value"),
            "json_roundtrip_nested": c2_get(unicode_req, "params", "nested", "ok") is True,
        }
        invoke("handle.close", {"handle": a2a_h})
        invoke("handle.close", {"handle": acp_h})
        invoke("handle.close", {"handle": mb_h})
        invoke("handle.close", {"handle": ev_h})

    skill_results = None
    if test_case.get("skill_catalog") is True:
        sk_h = c2_str(c2_get(invoke("skills.create", {}), "handle"))
        invoke(
            "skills.register",
            {"handle": sk_h, "name": "incident-review", "description": "Review incident evidence", "content": "Check the timeline and preserve supporting evidence."},
        )
        invoke(
            "skills.register",
            {"handle": sk_h, "name": "deployment", "description": "Deploy changes safely", "content": "Confirm rollback steps before deployment."},
        )
        catalog_prompt = c2_get(invoke("skills.prompt", {"handle": sk_h, "max_items": 10}), "prompt")
        catalog_compact = c2_get(invoke(
            "skills.prompt",
            {"handle": sk_h, "max_items": 10, "catalog_format": "compact"},
        ), "prompt")
        invalid_fmt_rej = c2_is_err(
            "skills.prompt",
            {"handle": sk_h, "max_items": 10, "catalog_format": "unsupported"},
        )
        search_names = c2_get(invoke("skills.search", {"handle": sk_h, "query": "incident", "limit": 5}), "skills")
        act1 = invoke("skills.activate", {"handle": sk_h, "name": "incident-review", "max_active": 1})
        act2 = invoke("skills.activate", {"handle": sk_h, "name": "deployment", "max_active": 1})
        active_skills = c2_get(invoke("skills.active", {"handle": sk_h}), "active_skills")
        sk_dir_root = C2Path(unique_temp_dir("ish-conformance-skill-"))
        sk_dir = sk_dir_root / "field-guide"
        ref_dir = sk_dir / "references"
        c2_os.makedirs(ref_dir, exist_ok=True)
        ref_md = "---\nname: field-guide\ndescription: Read trace detail\n---\n# Field Guide\nUse trace ids.\n"
        (sk_dir / "SKILL.md").write_text(ref_md, encoding="utf-8")
        (ref_dir / "trace.md").write_text("trace-id: span-7\n", encoding="utf-8")
        load1 = invoke("skills.add_search_path", {"handle": sk_h, "path": str(sk_dir_root)})
        load2 = invoke("skills.add_search_path", {"handle": sk_h, "path": str(sk_dir_root)})
        parsed = invoke("skills.parse_markdown", {"content": ref_md})
        ref_files = c2_get(invoke(
            "skills.list_files",
            {"skill_dir": str(sk_dir), "subdir": "references"},
        ), "files")
        ref_text = c2_get(invoke(
            "skills.read_reference",
            {"skill_dir": str(sk_dir), "skill_name": "field-guide", "relative_path": "references/trace.md"},
        ), "content")
        invoke(
            "skills.register",
            {"handle": sk_h, "name": "retire-me", "description": "Temporary", "content": "Remove this skill"},
        )
        rem1 = c2_get(invoke("skills.remove", {"handle": sk_h, "name": "retire-me"}), "removed")
        rem2 = c2_get(invoke("skills.remove", {"handle": sk_h, "name": "retire-me"}), "removed")
        missing_after = c2_get(invoke("skills.get", {"handle": sk_h, "name": "retire-me"}), "content") is None
        invoke("handle.close", {"handle": sk_h})
        temp_guards.append(TempDirGuard(sk_dir_root))

        load_diagnostics = c2_get(load1, "diagnostics")
        skill_results = {
            "catalog_prompt": catalog_prompt,
            "catalog_compact_prompt": catalog_compact,
            "invalid_catalog_format_rejected": invalid_fmt_rej,
            "search_names": search_names,
            "activation_content": c2_get(act1, "content"),
            "second_activation_content": c2_get(act2, "content"),
            "active_skills": active_skills,
            "evicted": c2_get(act2, "evicted"),
            "reference_files": ref_files,
            "reference_text": ref_text,
            "reference_frontmatter": c2_get(parsed, "frontmatter"),
            "reference_body": c2_get(parsed, "body"),
            "loaded_skills": c2_get(load1, "loaded"),
            "load_diagnostic_count": len(load_diagnostics) if isinstance(load_diagnostics, list) else 0,
            "duplicate_loaded_skills": c2_get(load2, "loaded"),
            "removed": rem1,
            "removed_again": rem2,
            "removed_skill_is_missing": missing_after,
        }

    skill_limit_results = None
    if test_case.get("skill_catalog_limits") is True:
        h = c2_str(c2_get(invoke("skills.create", {}), "handle"))
        for idx in range(41):
            invoke(
                "skills.register",
                {
                    "handle": h,
                    "name": f"limit-probe-{idx:02d}",
                    "description": f"Description {idx}",
                    "content": f"Skill content {idx}",
                },
            )
        neg_search_err = c2_err_message("skills.search", {"handle": h, "query": "limit-probe", "limit": -1}) or ""
        neg_prompt_err = c2_err_message("skills.prompt", {"handle": h, "max_items": -1}) or ""
        p41 = c2_str(c2_get(invoke("skills.prompt", {"handle": h, "max_items": 41}), "prompt"))
        skill_limit_results = {
            "default_search_names": c2_get(invoke("skills.search", {"handle": h, "query": "limit-probe", "limit": 10}), "skills"),
            "zero_search_names": c2_get(invoke("skills.search", {"handle": h, "query": "limit-probe", "limit": 0}), "skills"),
            "default_prompt": c2_get(invoke("skills.prompt", {"handle": h}), "prompt"),
            "zero_prompt": c2_get(invoke("skills.prompt", {"handle": h, "max_items": 0}), "prompt"),
            "explicit_prompt_contains_last_skill": "- **limit-probe-40**: Description 40" in p41,
            "negative_search_error": neg_search_err,
            "negative_prompt_error": neg_prompt_err,
        }
        invoke("handle.close", {"handle": h})

    if test_case.get("prompt_helpers") is True:
        assembled = c2_get(invoke(
            "prompt.assemble",
            {
                "base_instructions": "Base rules",
                "subagents": [{"name": "researcher", "description": "Find sources"}],
                "context_projections": [{"key": "ticket", "value": "T-42"}],
                "context_block": "Context tools available",
            },
        ), "prompt")
        cacheable = c2_get(invoke("model.cacheable_text", {"content": "stable instructions"}), "block")
        prompt_results = {
            "assembled_prompt": assembled,
            "cacheable_block": cacheable,
        }
    else:
        prompt_results = None

    security_results = None
    if test_case.get("security_policy") is True:
        def_p = c2_str(c2_get(invoke("permissions.create", {}), "handle"))
        perm_h = c2_str(c2_get(invoke(
            "permissions.create",
            {"rules": [{"paths": ["/safe/*"], "operations": ["read"], "mode": "allow"}], "default_mode": "deny"},
        ), "handle"))
        dp_h = c2_str(c2_get(invoke(
            "data_policy.create",
            {
                "rules": [{"agent_pattern": "worker", "source_tool_pattern": "fetch", "target_tool_pattern": "summarize", "mode": "allow"}],
                "default_mode": "deny",
                "mask_secrets": True,
                "mask_pii": True,
            },
        ), "handle"))
        def_dp_h = c2_str(c2_get(invoke("data_policy.create", {}), "handle"))
        dec = invoke(
            "permissions.explain_file_tool",
            {"handle": perm_h, "tool_name": "read", "path": "/safe/config"},
        )
        # Note: check permissions.check vs check_file_tool!
        _ = dec
        perm_def_allow = c2_get(invoke(
            "permissions.check",
            {"handle": def_p, "operation": "read", "path": "/unmatched"},
        ), "allowed")
        perm_exp_check = invoke(
            "permissions.check",
            {"handle": perm_h, "operation": "read", "path": "/safe/config"},
        )
        perm_def_deny = c2_get(invoke(
            "permissions.check",
            {"handle": perm_h, "operation": "write", "path": "/unmatched"},
        ), "allowed")
        dp_allow = c2_get(invoke(
            "data_policy.check",
            {"handle": dp_h, "agent_name": "worker", "source_tool": "fetch", "target_tool": "summarize"},
        ), "allowed")
        dp_deny = c2_get(invoke(
            "data_policy.check",
            {"handle": dp_h, "agent_name": "worker", "source_tool": "other", "target_tool": "summarize"},
        ), "allowed")
        dp_omitted = c2_get(invoke(
            "data_policy.check",
            {"handle": def_dp_h, "agent_name": "worker", "source_tool": "source", "target_tool": "target"},
        ), "allowed")
        norm_san = invoke(
            "data_policy.normalize_callback_result",
            {"action": "sanitize", "result": {"allowed": True, "sanitized_payload": "sanitized"}},
        )
        policy_payload_length_utf8 = c2_get(invoke("data_policy.payload_length", {"payload": "é🙂"}), "payload_length")
        norm_ok = invoke(
            "data_policy.normalize_callback_result",
            {"action": "authorize", "result": {"allowed": True}},
        )
        norm_no = invoke(
            "data_policy.normalize_callback_result",
            {"action": "authorize", "result": {"allowed": False}},
        )
        sanitized = c2_get(invoke(
            "data_policy.sanitize",
            {"handle": dp_h, "payload": "password=hunter2 alice@example.com"},
        ), "sanitized")
        m_h = c2_str(c2_get(invoke(
            "security.masker.create",
            {"known_secrets": [], "session_id": "session-a", "tenant_id": "tenant-a", "default_ttl_secs": 60},
        ), "handle"))
        s_ref = c2_str(c2_get(invoke(
            "security.masker.register",
            {"handle": m_h, "secret": "secret-value", "provenance": "conformance"},
        ), "reference"))
        m_info = invoke("security.masker.info", {"handle": m_h})
        m_has = c2_get(invoke("security.masker.has", {"handle": m_h, "token": s_ref}), "has_token")
        m_val = c2_get(invoke("security.masker.valid", {"handle": m_h, "token": s_ref}), "valid")
        m_res = c2_get(invoke(
            "security.masker.resolve",
            {"handle": m_h, "token": s_ref, "principal": "agent", "target_tool": "*", "argument_path": "*"},
        ), "secret")

        security_results = {
            "permissions_default_allow": perm_def_allow,
            "permissions_explicit_allow": c2_get(perm_exp_check, "allowed"),
            "permissions_default_deny": perm_def_deny,
            "permissions_explain_source": c2_get(perm_exp_check, "source"),
            "permissions_matched_pattern": c2_get(perm_exp_check, "matched_pattern"),
            "policy_explicit_allow": dp_allow,
            "policy_default_deny": dp_deny,
            "policy_omitted_default_allow": dp_omitted,
            "policy_callback_payload_allowed": c2_get(norm_ok, "allowed"),
            "policy_callback_payload_denied": c2_get(norm_no, "allowed"),
            "policy_callback_payload_length_utf8": policy_payload_length_utf8,
            "policy_callback_sanitized": c2_get(norm_san, "sanitized_payload"),
            "policy_callback_missing_context_is_null": True,
            "sanitized": sanitized,
            "masker_session_id": c2_get(m_info, "session_id"),
            "masker_tenant_id": c2_get(m_info, "tenant_id"),
            "masker_default_ttl_secs": c2_get(m_info, "default_ttl_secs"),
            "masker_token_present": m_has,
            "masker_token_valid": m_val,
            "masker_resolved_secret": m_res,
        }
        for h in [def_p, perm_h, dp_h, def_dp_h, m_h]:
            invoke("handle.close", {"handle": h})

    data_plane_results = None
    if test_case.get("data_plane_tables") is True:
        obj_h = c2_str(c2_get(invoke("data.object.create", {}), "handle"))
        obj_ref = c2_str(c2_get(invoke(
            "data.object.store",
            {"handle": obj_h, "text": "portable object payload"},
        ), "reference"))
        obj_text = c2_get(invoke("data.object.get_str", {"handle": obj_h, "reference": obj_ref}), "text")
        obj_missing_null = c2_get(invoke(
            "data.object.get",
            {"handle": obj_h, "reference": "missing-object-reference"},
        ), "bytes") is None
        obj_contains = c2_get(invoke("data.object.contains", {"handle": obj_h, "reference": obj_ref}), "contains")
        obj_before_del = c2_get(invoke("data.object.len", {"handle": obj_h}), "count")
        bin_ref = c2_str(c2_get(invoke("data.object.store", {"handle": obj_h, "bytes": [255, 0]}), "reference"))
        bin_not_text = c2_get(invoke("data.object.get_str", {"handle": obj_h, "reference": bin_ref}), "text") is None
        obj_bin_del = c2_get(invoke("data.object.delete", {"handle": obj_h, "reference": bin_ref}), "deleted")
        obj_after_del = c2_get(invoke("data.object.len", {"handle": obj_h}), "count")
        invoke("data.object.clear", {"handle": obj_h})
        obj_after_clear = c2_get(invoke("data.object.len", {"handle": obj_h}), "count")

        blob_dir = C2Path(unique_temp_dir("ish-conformance-blob-"))
        bl_h = c2_str(c2_get(invoke("data.blob.create", {"directory": str(blob_dir)}), "handle"))
        blob = invoke(
            "data.blob.store",
            {"handle": bl_h, "text": "portable blob payload", "mime_type": "text/plain", "filename": "conformance.txt"},
        )
        blob_ref = c2_str(c2_get(blob, "reference"))
        cache_before = invoke("data.blob.cache_stats", {"handle": bl_h})
        def_blob_ref = c2_str(c2_get(invoke(
            "data.blob.store",
            {"handle": bl_h, "text": "default mime payload"},
        ), "reference"))
        blob_meta = c2_get(invoke("data.blob.metadata", {"handle": bl_h, "reference": blob_ref}), "metadata")
        blob_path = c2_str(c2_get(invoke("data.blob.path", {"handle": bl_h, "reference": blob_ref}), "path"))
        path_matches = c2_str_opt(c2_get(blob_meta, "path")) == blob_path and C2Path(blob_path).exists()
        blob_contains = c2_get(invoke("data.blob.contains", {"handle": bl_h, "reference": blob_ref}), "contains")
        blob_text = c2_utf8(c2_get(invoke("data.blob.get", {"handle": bl_h, "reference": blob_ref}), "bytes"))
        def_mime = c2_get(invoke(
            "data.blob.metadata",
            {"handle": bl_h, "reference": def_blob_ref},
        ), "metadata", "mime_type")
        invoke("data.blob.clear", {"handle": bl_h})
        cache_after = invoke("data.blob.cache_stats", {"handle": bl_h})
        contains_after = c2_get(invoke("data.blob.contains", {"handle": bl_h, "reference": blob_ref}), "contains")

        z_h = c2_str(c2_get(invoke(
            "data.blob.create",
            {"directory": str(blob_dir / "zero-cache"), "cache_capacity_bytes": 0},
        ), "handle"))
        z_ref = c2_str(c2_get(invoke(
            "data.blob.store",
            {"handle": z_h, "text": "uncached blob", "mime_type": "text/plain"},
        ), "reference"))
        ovr_stats = invoke("data.blob.cache_stats", {"handle": z_h})
        ovr_text = c2_utf8(c2_get(invoke("data.blob.get", {"handle": z_h, "reference": z_ref}), "bytes"))

        max_h = c2_str(c2_get(invoke(
            "data.blob.create",
            {"directory": str(blob_dir / "max-cache"), "cache_capacity_bytes": 9007199254740991},
        ), "handle"))
        max_cap = c2_get(invoke("data.blob.cache_stats", {"handle": max_h}), "cache_capacity_bytes")
        rejects_neg = c2_is_err(
            "data.blob.create",
            {"directory": str(blob_dir / "neg"), "cache_capacity_bytes": -1},
        )
        rejects_unsafe = c2_is_err(
            "data.blob.create",
            {"directory": str(blob_dir / "unsafe"), "cache_capacity_bytes": 9007199254740992},
        )

        sp_h = c2_str(c2_get(invoke("scratchpad.create", {"node_id": "node-a"}), "handle"))
        invoke("scratchpad.set", {"handle": sp_h, "key": "task", "value": {"phase": 1}, "timestamp": 10})
        invoke(
            "scratchpad.merge",
            {"handle": sp_h, "entries": {"task": {"value": {"phase": 0}, "timestamp": 9, "node_id": "node-b"}}},
        )
        invoke(
            "scratchpad.merge",
            {"handle": sp_h, "entries": {"task": {"value": {"phase": 2}, "timestamp": 10, "node_id": "node-z"}}},
        )
        invoke(
            "scratchpad.merge",
            {"handle": sp_h, "entries": {"task": {"value": {"phase": 3}, "timestamp": 10, "node_id": "node-y"}}},
        )
        sp_val = c2_get(invoke("scratchpad.get", {"handle": sp_h, "key": "task"}), "value")
        sp_exp = c2_get(invoke("scratchpad.export", {"handle": sp_h}), "task")

        data_plane_results = {
            "object_text": obj_text,
            "object_missing_is_null": obj_missing_null,
            "object_contains": obj_contains,
            "object_count_before_delete": obj_before_del,
            "object_binary_is_not_text": bin_not_text,
            "object_binary_deleted": obj_bin_del,
            "object_count_after_delete": obj_after_del,
            "object_count_after_clear": obj_after_clear,
            "blob_text": blob_text,
            "blob_mime_type": c2_get(blob_meta, "mime_type"),
            "blob_default_mime_type": def_mime,
            "blob_cache_capacity_bytes": c2_get(cache_before, "cache_capacity_bytes"),
            "blob_cached_bytes_before_clear": c2_get(cache_before, "cached_bytes"),
            "blob_path_matches_metadata": path_matches,
            "blob_contains": blob_contains,
            "blob_cached_bytes_after_clear": c2_get(cache_after, "cached_bytes"),
            "blob_contains_after_clear": contains_after,
            "blob_override_capacity_bytes": c2_get(ovr_stats, "cache_capacity_bytes"),
            "blob_override_cached_bytes": c2_get(ovr_stats, "cached_bytes"),
            "blob_override_text": ovr_text,
            "blob_max_capacity_bytes": max_cap,
            "blob_rejects_negative_capacity": rejects_neg,
            "blob_rejects_unsafe_capacity": rejects_unsafe,
            "scratchpad_value": sp_val,
            "scratchpad_timestamp": c2_get(sp_exp, "timestamp"),
            "scratchpad_node_id": c2_get(sp_exp, "node_id"),
        }
        for h in [sp_h, max_h, z_h, bl_h, obj_h]:
            invoke("handle.close", {"handle": h})
        temp_guards.append(TempDirGuard(blob_dir))

    # ---- run_case, part 3 (main.rs: portable helpers .. subagent config validation) ----
    def _c3_at(value, *path):
        """Rust's `value[a][b]..`: a missing member or index is null."""
        for step in path:
            if isinstance(step, int):
                value = value[step] if isinstance(value, list) and 0 <= step < len(value) else None
            else:
                value = value.get(step) if isinstance(value, dict) else None
        return value

    def _c3_str(value):
        """`as_str().unwrap_or_default()`."""
        return value if isinstance(value, str) else ""

    def _c3_len(value):
        """`as_array().map(|v| v.len()).unwrap_or(0)`."""
        return len(value) if isinstance(value, list) else 0

    def _c3_rust_json(value):
        """serde_json's `to_string` (compact, sorted members)."""
        return json.dumps(value, sort_keys=True, separators=(",", ":"))

    def _c3_err_message(operation, payload):
        try:
            invoke(operation, payload)
        except InvokeError as error:
            return error.message
        return None

    def _c3_is_err(operation, payload):
        try:
            invoke(operation, payload)
        except InvokeError:
            return True
        return False

    portable_helper_results = None
    abi_validation_probe_results = None
    if kind == "portable_rust_helpers":
        probes = test_case.get("abi_validation_probes")
        probes = list(probes) if isinstance(probes, list) else []
        validation_rows = []
        for probe in probes:
            operation = _c3_str(probe.get("operation"))
            payload = probe.get("payload")
            validation = invoke("abi.validate", {"operation": operation, "payload": payload})
            validation_rows.append({
                "operation": operation,
                "probe_id": probe.get("probe_id"),
                "validation": validation,
            })
        abi_validation_probe_results = validation_rows
        bm_h = _c3_str(invoke("bm25.create", {"k1": 1.2, "b": 0.4}).get("handle"))
        perm_h = _c3_str(invoke(
            "permissions.create",
            {"rules": [{"paths": ["secret/**"], "operations": ["read"], "mode": "deny"}], "default_mode": "allow"},
        ).get("handle"))
        env_dir = unique_temp_dir("ish-conformance-env-")
        src_path = Path(env_dir) / "source.txt"
        src_path.write_text("environment baseline")
        fp = invoke("env.fingerprint", {"base_dir": str(env_dir), "max_files": 1})
        empty_fp = invoke("env.fingerprint", {"base_dir": str(env_dir), "max_files": 0})
        max_safe_fp = invoke("env.fingerprint", {"base_dir": str(env_dir), "max_files": 9007199254740991})
        unchanged = invoke("env.verify", {"base_dir": str(env_dir), "file_hashes": fp.get("file_hashes")}).get("drift")
        src_path.write_text("environment changed")
        modified = invoke("env.verify", {"base_dir": str(env_dir), "file_hashes": fp.get("file_hashes")}).get("drift")
        src_path.unlink()
        deleted = invoke("env.verify", {"base_dir": str(env_dir), "file_hashes": fp.get("file_hashes")}).get("drift")
        unknown_err = _c3_err_message("not.a.real.operation", {})
        rejects_neg_mf = _c3_is_err("env.fingerprint", {"base_dir": str(env_dir), "max_files": -1})
        rejects_unsafe_mf = _c3_is_err("env.fingerprint", {"base_dir": str(env_dir), "max_files": 9007199254740992})

        off_dir = unique_temp_dir("ish-conformance-offload-")
        at_limit = invoke(
            "context.offload_output",
            {"output": "0123456789", "max_bytes": 10, "directory": str(off_dir)},
        ).get("offloaded")
        offloaded = _c3_str(invoke(
            "context.offload_output",
            {"output": "0123456789", "max_bytes": 4, "directory": str(off_dir), "entity_name": "parity", "span_id": "probe", "preview_chars": 3},
        ).get("offloaded"))
        art_path = None
        start = offloaded.find("file://")
        if start >= 0:
            url = offloaded[start:].split("]")[0]
            try:
                parsed = urllib.parse.urlparse(url)
                if parsed.scheme == "file":
                    art_path = urllib.request.url2pathname(parsed.path)
            except ValueError:
                art_path = None
        art_matches = False
        if art_path is not None:
            try:
                art_matches = Path(art_path).read_text() == "0123456789"
            except (OSError, UnicodeDecodeError):
                art_matches = False
        prev_matches = "10 bytes offloaded" in offloaded and "Preview:\n012..." in offloaded
        rej_neg_off = _c3_is_err(
            "context.offload_output",
            {"output": "x", "max_bytes": -1, "directory": str(off_dir)},
        )
        rej_neg_prev = _c3_is_err(
            "context.offload_output",
            {"output": "x", "max_bytes": 0, "directory": str(off_dir), "preview_chars": -1},
        )
        inv_out_err = _c3_err_message("context.offload_output", {"output": 3, "directory": str(off_dir)})

        first_id = invoke(
            "bm25.add",
            {"handle": bm_h, "text": "Aster deployment rollback", "metadata": {"tag": "ops"}},
        ).get("doc_id")
        invoke("bm25.add", {"handle": bm_h, "text": "Beta incident"})
        tokens = invoke("bm25.tokenize", {"handle": bm_h, "text": "Aster BETA_2"}).get("tokens")
        doc_count = invoke("bm25.num_docs", {"handle": bm_h}).get("num_docs")
        search_results = invoke("bm25.search", {"handle": bm_h, "query": "aster", "top_k": 5}).get("results")
        search_hits = [h.get("doc_id") for h in search_results] if isinstance(search_results, list) else []
        search_metadata = _c3_at(
            invoke("bm25.search", {"handle": bm_h, "query": "aster", "top_k": 5}),
            "results", 0, "metadata",
        )

        p_read = invoke(
            "permissions.check_file_tool",
            {"handle": perm_h, "tool_name": "read_file", "path": "secret/api-key"},
        ).get("allowed")
        p_exp = invoke(
            "permissions.explain_file_tool",
            {"handle": perm_h, "tool_name": "read_file", "path": "secret/api-key"},
        ).get("decision")
        p_write = invoke(
            "permissions.check_file_tool",
            {"handle": perm_h, "tool_name": "write_file", "path": "secret/config"},
        ).get("allowed")
        p_unk = invoke(
            "permissions.check_file_tool",
            {"handle": perm_h, "tool_name": "custom_tool", "path": "secret/api-key"},
        ).get("allowed")
        p_unk_exp = invoke(
            "permissions.explain_file_tool",
            {"handle": perm_h, "tool_name": "custom_tool", "path": "secret/api-key"},
        ).get("decision")

        sha = invoke("crypto.sha256", {"text": "conformance"}).get("sha256")
        modified_entry = _c3_at(modified, "source.txt")
        detects_mod = (
            isinstance(modified_entry, list)
            and _c3_at(modified_entry, 1) != _c3_at(fp, "file_hashes", "source.txt")
        )
        deleted_entry = _c3_at(deleted, "source.txt")
        detects_del = isinstance(deleted_entry, list) and _c3_at(deleted_entry, 1) == "DELETED"

        skill_handle = _c3_str(invoke("skills.create", {}).get("handle"))
        invoke(
            "skills.register",
            {
                "handle": skill_handle, "name": "release", "description": "release checks",
                "content": "Run tests before release.",
            },
        )
        activation = invoke(
            "skills.activate_stateless",
            {"handle": skill_handle, "name": "release", "active_skills": ["previous"], "max_active": 1},
        )
        skill_get_default = invoke("skills.get", {"handle": skill_handle, "name": "release"})
        skill_get_directory = invoke("skills.get", {"handle": skill_handle, "name": "release", "include_directory": True})
        provider_config = invoke(
            "model.provider.normalize",
            {
                "provider": "openai_chat", "model": "fixture-model",
                "base_url": "https://fixture.example/v1///", "api_key": "fixture-key",
                "max_output_tokens": 128, "retry_attempts": 2,
                "prompt_cost_per_million_tokens": 1.0,
            },
        )
        sqlite_config = invoke("sqlite.dsn.parse", {"dsn": "sqlite:///tmp/ish-conformance.db"})
        percentile_config = invoke("statistics.percentiles", {"values": [1, 2, 3, 4]})
        invoke("handle.close", {"handle": skill_handle})
        operation_probes = {}
        for probe in test_case.get("operation_probes") or []:
            operation = _c3_str(probe.get("operation"))
            key = probe.get("key") if isinstance(probe.get("key"), str) else operation
            payload = probe.get("payload")
            operation_probes[key] = invoke(operation, payload)
        centralized_ops = {
            "skill_activation": {
                "name": activation.get("name"), "content": activation.get("content"),
                "active_skills": activation.get("active_skills"), "evicted": activation.get("evicted"),
            },
            "model_provider": {
                "model": provider_config.get("model"), "base_url": provider_config.get("base_url"),
                "api_key": provider_config.get("api_key"), "max_output_tokens": provider_config.get("max_output_tokens"),
                "retry_attempts": provider_config.get("retry_attempts"),
                "prompt_cost_per_million_tokens": provider_config.get("prompt_cost_per_million_tokens"),
            },
            "sqlite_dsn": {"scheme": sqlite_config.get("scheme"), "path": sqlite_config.get("path")},
            "percentiles": percentile_config,
            "skill_get_directory": {
                "default_omitted": not (isinstance(skill_get_default, dict) and "directory" in skill_get_default),
                "requested_included": isinstance(skill_get_directory, dict) and "directory" in skill_get_directory,
                "requested_is_null": _c3_at(skill_get_directory, "directory") is None,
            },
            "operation_probes": operation_probes,
        }

        def _c3_hash_count(value):
            hashes = _c3_at(value, "file_hashes")
            return len(hashes) if isinstance(hashes, dict) else 0

        portable_helper_results = {
            "abi_generic_sha256": sha,
            "abi_generic_unknown_error": unknown_err,
            "bm25_tokens": tokens,
            "bm25_doc_count": doc_count,
            "bm25_first_id": first_id,
            "bm25_search_ids": search_hits,
            "bm25_search_metadata": search_metadata,
            "permission_file_tool_allowed": p_read,
            "permission_explanation": p_exp,
            "permission_write_tool_allowed": p_write,
            "permission_unknown_tool_allowed": p_unk,
            "permission_unknown_tool_explanation": p_unk_exp,
            "environment_max_files_one_count": _c3_hash_count(fp),
            "environment_max_files_zero_count": _c3_hash_count(empty_fp),
            "environment_max_files_safe_boundary_count": _c3_hash_count(max_safe_fp),
            "environment_unchanged_empty": isinstance(unchanged, dict) and len(unchanged) == 0,
            "environment_detects_modification": detects_mod,
            "environment_detects_deletion": detects_del,
            "environment_rejects_negative_max_files": rejects_neg_mf,
            "environment_rejects_unsafe_max_files": rejects_unsafe_mf,
            "context_offload_exact_limit_returns_none": at_limit is None,
            "context_offload_over_limit_preview_matches": prev_matches,
            "context_offload_artifact_content_matches": art_matches,
            "context_offload_rejects_negative_max_bytes": rej_neg_off,
            "context_offload_rejects_negative_preview_chars": rej_neg_prev,
            "context_offload_invalid_output_error": inv_out_err,
            "centralized_ops": centralized_ops,
        }
        if test_case.get("id") == "portable_rust_helper_apis":
            fleet_handle = _c3_str(invoke("async_jobs.create", {}).get("handle"))
            fleet_tools = invoke("async_job.tool_definitions", {}).get("tools")
            unknown = invoke(
                "async_jobs.tool_action",
                {
                    "handle": fleet_handle, "tool_name": "launch_subagent",
                    "arguments": {"subagent_name": "missing", "prompt": "work"}, "subagents": ["worker"],
                },
            )
            launched = invoke(
                "async_jobs.tool_action",
                {
                    "handle": fleet_handle, "tool_name": "launch_subagent",
                    "arguments": {"subagent_name": "worker", "prompt": "work"}, "subagents": ["worker"],
                },
            )
            job_id = _c3_str(_c3_at(launched, "job", "job_id"))
            callback_result = invoke(
                "async_jobs.callback_result",
                {"handle": fleet_handle, "job_id": job_id, "result": "fixture result"},
            )
            checked = invoke(
                "async_jobs.tool_action",
                {
                    "handle": fleet_handle, "tool_name": "check_subagent",
                    "arguments": {"job_id": job_id}, "subagents": ["worker"],
                },
            )
            portable_helper_results["async_delegation"] = {
                "tool_names": [t.get("name") for t in (fleet_tools if isinstance(fleet_tools, list) else []) if isinstance(t.get("name"), str)],
                "unknown_subagent_text": unknown.get("text"),
                "launch_action": launched.get("action"),
                "launch_status": _c3_at(launched, "job", "status"),
                "callback_updated": callback_result.get("updated"),
                "completed_status": callback_result.get("status"),
                "completed_text_contains_result": "fixture result" in _c3_str(checked.get("text")),
            }
            invoke("handle.close", {"handle": fleet_handle})
            source = "# Release Guide\n\nAlpha describes deployment.\n\nBeta describes rollback.\n"
            index_handle = _c3_str(invoke(
                "document_index.create",
                {"source": source, "format_hint": "markdown"},
            ).get("handle"))
            index_args = {"handle": index_handle}
            inspected = _c3_str(invoke("document_index.inspect", dict(index_args)).get("output"))
            searched = _c3_str(invoke(
                "document_index.search",
                {"handle": index_handle, "query": "deployment"},
            ).get("output"))
            compared = _c3_str(invoke("document_index.compare", {"handle": index_handle, "queries": [{"label": "deploy", "query": "deployment"}, {"label": "rollback", "query": "rollback"}]}).get("output"))
            read = _c3_str(invoke(
                "document_index.read",
                {"handle": index_handle, "start_line": 1, "end_line": 2},
            ).get("output"))
            index_stats = invoke("document_index.stats", index_args)
            portable_helper_results["document_index"] = {
                "format": index_stats.get("format"), "inspect_has_section": "Release Guide" in inspected,
                "search_has_deployment": "deployment" in searched,
                "compare_has_labels": "deploy:" in compared and "rollback:" in compared,
                "read_has_title": "Release Guide" in read, "inspect_calls": index_stats.get("inspect_calls"),
                "search_calls": index_stats.get("search_calls"), "read_calls": index_stats.get("read_calls"),
            }
            invoke("handle.close", {"handle": index_handle})
            stream_handle = _c3_str(invoke("agui.stream.create", {}).get("handle"))
            invoke(
                "agui.stream.emit",
                {"handle": stream_handle, "event_type": "token", "data": {"text": "hello"}, "timestamp": 123.0},
            )
            stream_event = invoke("agui.stream.receive", {"handle": stream_handle})
            invoke("agui.stream.close", {"handle": stream_handle})
            closed_event = invoke("agui.stream.receive", {"handle": stream_handle})
            closed_emit_rejected = _c3_is_err(
                "agui.stream.emit",
                {"handle": stream_handle, "event_type": "done", "data": {}, "timestamp": 123.0},
            )
            portable_helper_results["agui_stream"] = {
                "status": stream_event.get("status"), "event_type": _c3_at(stream_event, "event", "event_type"),
                "data": _c3_at(stream_event, "event", "data"), "sse": stream_event.get("sse"),
                "closed_status": closed_event.get("status"), "closed_emit_rejected": closed_emit_rejected,
            }
            invoke("handle.close", {"handle": stream_handle})
        if test_case.get("id") in ("workflow_spec_validation", "workflow_fanout_conditional_loop_and_replay"):
            graph_connector = MemoryConnector()
            graph_store = client().open_persistence_connector(
                typed(PersistenceOpenConnectorRequest, {"mode": "Memory", "capacity": 128, "overflow_policy": "Reject"}),
                graph_connector.handler(),
                None,
            )
            persistence_handle = graph_store.handle_id()
            graph = {
                "entry": "start", "max_steps": 24,
                "nodes": [
                    {"id": "start", "kind": "step", "handler": "noop"},
                    {"id": "map", "kind": "map_fan_out", "handler": "map_item", "items_path": "items", "output_key": "mapped", "max_concurrency": 2},
                    {"id": "fork", "kind": "step", "handler": "noop"},
                    {"id": "branch_a", "kind": "step", "handler": "branch_a"},
                    {"id": "branch_b", "kind": "step", "handler": "branch_b"},
                    {"id": "join", "kind": "step", "handler": "noop", "join": True},
                    {"id": "draft", "kind": "step", "handler": "draft", "max_visits": 2},
                    {"id": "verify", "kind": "step", "handler": "noop"},
                ],
                "edges": {"start": ["map"], "map": ["fork"], "branch_a": ["join"], "branch_b": ["join"], "join": ["draft"], "draft": ["verify"]},
                "parallel_edges": {"fork": ["branch_a", "branch_b"]},
                "conditional_edges": {"verify": {"branches": [{"when": {"all": [{"op": "lt", "path": "score", "value": 0.8}, {"op": "gte", "path": "score", "value": 0.0}]}, "to": "draft"}], "default": "END"}},
                "reducers": {"ordered": "append", "sum": "sum"},
            }
            _c3_request = {
                "handle": persistence_handle,
                "workflow_id": "conformance-graph-run",
                "graph": graph,
                "initial_state": {"items": ["first", "second", "third"], "score": 0.0},
            }
            probe_state = WorkflowGraphProbeState()
            graph_result = graph_run(_c3_request, probe_state)
            calls_after_first = dict(probe_state.calls)
            replay_result = graph_run(_c3_request, probe_state)
            calls_after_replay = dict(probe_state.calls)
            evidence = dict(portable_helper_results) if isinstance(portable_helper_results, dict) else {}
            evidence["workflow_execution"] = {
                "status": graph_result.get("status"),
                "state": graph_result.get("state"),
                "step_calls": sum(calls_after_first.values()),
                "replay_state_matches": replay_result.get("state") == graph_result.get("state"),
                "replay_added_calls": sum(calls_after_replay.values()) - sum(calls_after_first.values()),
                "map_calls": calls_after_replay.get("map_item", 0),
                "branch_a_calls": calls_after_replay.get("branch_a", 0),
                "branch_b_calls": calls_after_replay.get("branch_b", 0),
                "draft_calls": calls_after_replay.get("draft", 0),
            }
            if test_case.get("id") == "workflow_fanout_conditional_loop_and_replay":
                def _c3_approval_trial(_c3_handle, workflow_id):
                    approval_graph = {
                        "entry": "prepare",
                        "nodes": [
                            {"id": "prepare", "kind": "step", "handler": "prepare"},
                            {"id": "deploy", "kind": "step", "handler": "deploy", "requires_approval": True},
                        ],
                        "edges": {"prepare": ["deploy"], "deploy": ["END"]},
                    }
                    trial_request = {
                        "handle": _c3_handle, "workflow_id": workflow_id, "graph": approval_graph, "initial_state": {},
                    }
                    probe = WorkflowGraphProbeState()
                    pending = graph_run(trial_request, probe)
                    invoke(
                        "workflow.approve",
                        {"handle": _c3_handle, "snapshot_id": pending.get("snapshot_id")},
                    )
                    resumed = graph_run(trial_request, probe)
                    after_resume = sum(dict(probe.calls).values())
                    replayed = graph_run(trial_request, probe)
                    total = sum(dict(probe.calls).values())
                    return {
                        "pause_status": pending.get("status"), "approval_node": pending.get("node_id"),
                        "pre_approval_callback_count": 1, "resume_status": resumed.get("status"),
                        "post_resume_callback_count": after_resume, "replay_status": replayed.get("status"),
                        "replay_added_calls": total - after_resume,
                    }

                sqlite_handle = invoke("persistence.create", {"mode": "Memory"}).get("handle")
                if not isinstance(sqlite_handle, str):
                    raise InvokeError("SQLite persistence handle missing")
                approval_evidence = {
                    "connector": _c3_approval_trial(persistence_handle, "conformance-graph-approval-connector"),
                    "sqlite": _c3_approval_trial(sqlite_handle, "conformance-graph-approval-sqlite"),
                }
                invoke("handle.close", {"handle": sqlite_handle})
                evidence["workflow_approval_replay"] = approval_evidence
            portable_helper_results = evidence
            invoke("handle.close", {"handle": persistence_handle})
        invoke("handle.close", {"handle": bm_h})
        invoke("handle.close", {"handle": perm_h})
        temp_guards.append(TempDirGuard(off_dir))
        temp_guards.append(TempDirGuard(env_dir))

    plan_results = None
    if planning_handle is not None:
        ph = planning_handle
        plan_results = {
            "steps": invoke("plan.steps", {"handle": ph}).get("steps"),
            "markdown": invoke("plan.markdown", {"handle": ph}).get("markdown"),
        }
    if test_case.get("plan_state") is True:
        ph = _c3_str(invoke("plan.create", {}).get("handle"))
        invoke(
            "plan.update",
            {
                "handle": ph,
                "steps": [
                    {"title": "Inspect", "status": "completed", "notes": "evidence collected"},
                    {"id": "custom", "title": "Implement", "status": "in_progress", "notes": "patch pending"},
                ],
            },
        )
        plan_results = {
            "steps": invoke("plan.steps", {"handle": ph}).get("steps"),
            "markdown": invoke("plan.markdown", {"handle": ph}).get("markdown"),
        }
        invoke("handle.close", {"handle": ph})

    memory_results = None
    if test_case.get("agents_md_memory") is True:
        _c3_dir = unique_temp_dir("ish-conformance-agents-md-")
        p = Path(_c3_dir) / "AGENTS.md"
        p.write_text("# Project Notes\nExisting guidance.\n")
        ah = _c3_str(invoke("agents_md.create", {"path": str(p)}).get("handle"))
        initial = invoke("agents_md.load", {"handle": ah}).get("content")
        invoke("agents_md.append", {"handle": ah, "content": "Use the shared API."})
        invoke(
            "agents_md.append_pitfall",
            {"handle": ah, "pitfall": "Avoid stale state", "context": "cross-SDK"},
        )
        final_c = invoke("agents_md.load", {"handle": ah}).get("content")
        memory_results = {"initial": initial, "final": final_c}
        invoke("handle.close", {"handle": ah})
        temp_guards.append(TempDirGuard(_c3_dir))
    if portable_memory_handle is not None:
        mh = portable_memory_handle
        fac_h = _c3_str(invoke("memory.create", {}).get("handle"))
        invoke(
            "memory.store",
            {"handle": fac_h, "key": "default-scope-probe", "content": "Default scope is Rust-owned."},
        )
        fac_entry = _c3_at(invoke(
            "memory.search",
            {"handle": fac_h, "query": "Default scope is Rust-owned."},
        ), "results", 0)
        empty_scope_h = _c3_str(invoke("memory.create", {"default_scope": ""}).get("handle"))
        invoke(
            "memory.store",
            {"handle": empty_scope_h, "key": "empty-default-scope-probe", "content": "Empty default scope is Rust-owned."},
        )
        empty_scope_default_entry = _c3_at(invoke(
            "memory.search",
            {"handle": empty_scope_h, "query": "Empty default scope is Rust-owned."},
        ), "results", 0)
        search = invoke(
            "memory.search",
            {"handle": mh, "query": "quartz ledger invoice", "scope": "project"},
        )
        def_entry = _c3_at(invoke("memory.search", {"handle": mh, "query": "Remember the shared API."}), "results", 0)
        empty_entry = _c3_at(invoke("memory.search", {"handle": mh, "query": "A deliberate empty scope."}), "results", 0)
        def_val = invoke("memory.get", {"handle": mh, "key": "default-note"}).get("value")
        ovr_val = invoke("memory.get", {"handle": mh, "key": "invoice", "scope": "project"}).get("value")
        recall = invoke(
            "memory.recall",
            {"handle": mh, "query": "quartz ledger invoice", "scope": "project"},
        ).get("text")
        prompt_b = invoke("memory.prompt", {"handle": mh}).get("prompt_block")
        tool_names = [t.get("name") for t in (invoke("memory.agent_tools", {"handle": mh}).get("tools") or [])]
        pers_val = invoke("memory.get", {"handle": mh, "key": "model-note"}).get("value")

        invoke(
            "memory.store",
            {"handle": mh, "key": "async-adapter-probe", "content": "Stored through async API", "scope": "async"},
        )
        async_m = invoke(
            "memory.search",
            {"handle": mh, "query": "Stored through async API", "scope": "async"},
        ).get("results")
        async_m = list(async_m) if isinstance(async_m, list) else []
        async_v = invoke(
            "memory.get",
            {"handle": mh, "key": "async-adapter-probe", "scope": "async"},
        ).get("value")
        async_eq = (
            async_v == "Stored through async API"
            and len(async_m) == 1
            and async_m[0].get("scope") == "async"
            and async_m[0].get("key") == "async-adapter-probe"
            and async_m[0].get("content") == "Stored through async API"
        )

        invoke(
            "memory.store",
            {"handle": mh, "key": "shared-config", "content": "Alpha deployment target", "scope": "team"},
        )
        invoke(
            "memory.store",
            {"handle": mh, "key": "shared-config", "content": "Beta deployment target", "scope": "project"},
        )
        invoke(
            "memory.store",
            {"handle": mh, "key": "shared-config", "content": "Gamma deployment target", "scope": "team"},
        )
        dup_proj = invoke("memory.get", {"handle": mh, "key": "shared-config", "scope": "project"}).get("value")
        dup_unscoped = invoke("memory.get", {"handle": mh, "key": "shared-config"}).get("value")
        old_results = invoke("memory.search", {"handle": mh, "query": "Alpha deployment target"}).get("results")
        old_removed = isinstance(old_results, list) and len(old_results) == 0
        upd_s = invoke("memory.search", {"handle": mh, "query": "Gamma deployment target"}).get("results")
        upd_s = list(upd_s) if isinstance(upd_s, list) else []
        new_searchable = (
            len(upd_s) == 1
            and upd_s[0].get("scope") == "team"
            and upd_s[0].get("key") == "shared-config"
            and upd_s[0].get("content") == "Gamma deployment target"
        )
        invoke("memory.clear", {"handle": mh})
        cleared_v = invoke("memory.get", {"handle": mh, "key": "invoice", "scope": "project"}).get("value")
        invoke("handle.close", {"handle": fac_h})
        invoke("handle.close", {"handle": empty_scope_h})

        memory_results = {
            "default_scope_name": _c3_at(def_entry, "scope"),
            "factory_default_scope_name": _c3_at(fac_entry, "scope"),
            "empty_default_scope_name": _c3_at(empty_scope_default_entry, "scope"),
            "empty_scope_name": _c3_at(empty_entry, "scope"),
            "default_scope_value": def_val,
            "override_scope_value": ovr_val,
            "search_entries": search.get("results"),
            "recall_contains": recall,
            "prompt_contains": prompt_b,
            "tool_names": tool_names,
            "persisted_value": pers_val,
            "store_get_search_roundtrip": async_eq,
            "duplicate_scope_project_value": dup_proj,
            "duplicate_scope_unscoped_value": dup_unscoped,
            "old_terms_removed_after_overwrite": old_removed,
            "new_terms_searchable_after_overwrite": new_searchable,
            "cleared_value": cleared_v,
        }
        if test_case.get("durable_memory") is True:
            invoke(
                "memory.store",
                {"handle": mh, "key": "durable-pref", "content": "reusable preference", "scope": "user"},
            )
            persistence = durable_memory_persistence_handle
            assert persistence is not None
            reopened = _c3_str(invoke("memory.create", {"default_scope": "team", "persistence_handle": persistence, "namespace": "conformance-memory-user-a"}).get("handle"))
            isolated = _c3_str(invoke("memory.create", {"default_scope": "team", "persistence_handle": persistence, "namespace": "conformance-memory-user-b"}).get("handle"))
            reopened_value = invoke(
                "memory.get",
                {"handle": reopened, "key": "durable-pref", "scope": "user"},
            ).get("value")
            search_count = _c3_len(invoke(
                "memory.search",
                {"handle": reopened, "query": "reusable preference", "scope": "user"},
            ).get("results"))
            isolated_value = invoke(
                "memory.get",
                {"handle": isolated, "key": "durable-pref", "scope": "user"},
            ).get("value") is None
            memory_results["durable_reopened_value"] = reopened_value
            memory_results["durable_search_count"] = search_count
            memory_results["durable_namespace_isolated"] = isolated_value
            invoke("handle.close", {"handle": reopened})
            invoke("handle.close", {"handle": isolated})

    event_results = None
    if test_case.get("event_bus") is True:
        eb_h = _c3_str(invoke("events.create", {}).get("handle"))
        mb_h = _c3_str(invoke("events.mailbox.create", {}).get("handle"))
        sub = _c3_str(invoke("events.subscribe", {"handle": eb_h, "pattern": "tasks.ready"}).get("subscription"))
        invoke(
            "events.publish",
            {"handle": eb_h, "topic": "tasks.ready", "payload": {"task": "inspect", "attempt": 2}, "source": "conformance"},
        )
        poll = invoke("events.poll", {"subscription": sub})
        ev = _c3_at(invoke("events.history", {"handle": eb_h}), "events", 0)
        def_sub = _c3_str(invoke("events.subscribe", {"handle": eb_h, "pattern": "limit.default"}).get("subscription"))
        for idx in range(102):
            invoke(
                "events.publish",
                {"handle": eb_h, "topic": "limit.default", "payload": {"sequence": idx}, "source": "conformance"},
            )
        def_poll = invoke("events.poll", {"subscription": def_sub})
        z_sub = _c3_str(invoke("events.subscribe", {"handle": eb_h, "pattern": "limit.zero"}).get("subscription"))
        for idx in range(2):
            invoke(
                "events.publish",
                {"handle": eb_h, "topic": "limit.zero", "payload": {"sequence": idx}, "source": "conformance"},
            )
        z_poll = invoke("events.poll", {"subscription": z_sub, "limit": 0})
        neg_err = _c3_err_message("events.poll", {"subscription": z_sub, "limit": -1})
        invoke(
            "events.publish",
            {"handle": eb_h, "topic": "inbox.worker", "payload": {"message": "timestamp probe"}, "source": "conformance"},
        )
        inbox0 = _c3_len(invoke(
            "events.inbox",
            {"handle": eb_h, "agent": "worker", "since_timestamp": 0},
        ).get("events"))
        inbox_f = _c3_len(invoke(
            "events.inbox",
            {"handle": eb_h, "agent": "worker", "since_timestamp": 4102444800},
        ).get("events"))
        invoke(
            "events.mailbox.send",
            {"handle": mb_h, "topic": "stats.probe", "payload": {"sequence": 1}},
        )
        mb_stats = invoke("events.mailbox.stats", {"handle": mb_h})
        ovr_mb_h = _c3_str(invoke("events.mailbox.create", {"max_queue_messages": 1}).get("handle"))
        invoke(
            "events.mailbox.send",
            {"handle": ovr_mb_h, "topic": "override.probe", "payload": {"sequence": 1}},
        )
        invoke(
            "events.mailbox.send",
            {"handle": ovr_mb_h, "topic": "override.probe", "payload": {"sequence": 2}},
        )
        ovr_stats = invoke("events.mailbox.stats", {"handle": ovr_mb_h})
        tel_tags = invoke(
            "events.mailbox.telemetry_tags",
            {"message_class": "WorkflowStateTransitions", "status": "success"},
        ).get("tags")
        invoke("handle.close", {"handle": ovr_mb_h})
        invoke("handle.close", {"handle": mb_h})
        closed_mb_rej = _c3_is_err("events.mailbox.stats", {"handle": mb_h})
        invoke("handle.close", {"handle": eb_h})

        first_message = _c3_at(poll, "messages", 0)
        try:
            first_payload = json.loads(first_message if isinstance(first_message, str) else "{}")
        except ValueError:
            first_payload = None
        current_bytes = mb_stats.get("current_bytes")
        event_results = {
            "topic": _c3_at(ev, "topic"),
            "source": _c3_at(ev, "source"),
            "payload": first_payload,
            "lagged": poll.get("lagged"),
            "count": _c3_len(poll.get("messages")),
            "default_limit_count": _c3_len(def_poll.get("messages")),
            "zero_limit_count": _c3_len(z_poll.get("messages")),
            "negative_limit_error": neg_err,
            "telemetry_tags": tel_tags,
            "inbox_since_zero_count": inbox0,
            "inbox_since_future_count": inbox_f,
            "mailbox_stats_len": mb_stats.get("len"),
            "mailbox_stats_has_bytes": (current_bytes if isinstance(current_bytes, int) and not isinstance(current_bytes, bool) and current_bytes >= 0 else 0) > 0,
            "single_quota_override_len": ovr_stats.get("len"),
            "closed_mailbox_rejected": closed_mb_rej,
        }

    mailbox_a2a_limit_results = None
    if test_case.get("mailbox_a2a_limit_probes") is True:
        def _c3_cap_err(op, pl):
            try:
                invoke(op, pl)
                return "accepted"
            except InvokeError as e:
                return e.message

        def_mb = _c3_str(invoke("events.mailbox.create", {}).get("handle"))
        z_mb = _c3_str(invoke("events.mailbox.create", {"max_queue_messages": 0}).get("handle"))
        def_a2a = _c3_str(invoke("a2a.create", {}).get("handle"))
        z_cap_a2a = _c3_str(invoke("a2a.create", {"max_messages": 0}).get("handle"))
        z_hist_a2a = _c3_str(invoke("a2a.create", {}).get("handle"))

        mailbox_a2a_limit_results = {
            "mailbox_default_len": invoke("events.mailbox.stats", {"handle": def_mb}).get("len"),
            "mailbox_zero_len": invoke("events.mailbox.stats", {"handle": z_mb}).get("len"),
            "mailbox_negative_errors": {
                "max_queue_messages": _c3_cap_err("events.mailbox.create", {"max_queue_messages": -1}),
                "max_queue_bytes": _c3_cap_err("events.mailbox.create", {"max_queue_bytes": -1}),
                "max_message_bytes": _c3_cap_err("events.mailbox.create", {"max_message_bytes": -1}),
                "max_tenant_backlog_bytes": _c3_cap_err("events.mailbox.create", {"max_tenant_backlog_bytes": -1}),
            },
            "mailbox_fractional_errors": {
                "max_queue_messages": _c3_cap_err("events.mailbox.create", {"max_queue_messages": 1.5}),
                "max_queue_bytes": _c3_cap_err("events.mailbox.create", {"max_queue_bytes": 1.5}),
                "max_message_bytes": _c3_cap_err("events.mailbox.create", {"max_message_bytes": 1.5}),
                "max_tenant_backlog_bytes": _c3_cap_err("events.mailbox.create", {"max_tenant_backlog_bytes": 1.5}),
            },
            "a2a_default_history_count": _c3_len(invoke("a2a.history", {"handle": def_a2a}).get("messages")),
            "a2a_zero_capacity_history_count": _c3_len(invoke("a2a.history", {"handle": z_cap_a2a}).get("messages")),
            "a2a_zero_history_limit_count": _c3_len(invoke("a2a.history", {"handle": z_hist_a2a, "limit": 0}).get("messages")),
            "a2a_negative_errors": {
                "max_messages": _c3_cap_err("a2a.create", {"max_messages": -1}),
                "max_bytes": _c3_cap_err("a2a.create", {"max_bytes": -1}),
                "history_limit": _c3_cap_err("a2a.history", {"handle": def_a2a, "limit": -1}),
            },
            "a2a_fractional_errors": {
                "max_messages": _c3_cap_err("a2a.create", {"max_messages": 1.5}),
                "max_bytes": _c3_cap_err("a2a.create", {"max_bytes": 1.5}),
                "history_limit": _c3_cap_err("a2a.history", {"handle": def_a2a, "limit": 1.5}),
            },
            "protocol_registration_errors": {
                "mcp_tool_without_name": _c3_cap_err("mcp.server.register", {"kind": "tool", "descriptor": {"description": "no name"}, "has_handler": True}),
                "mcp_resource_with_numeric_uri": _c3_cap_err("mcp.server.register", {"kind": "resource", "descriptor": {"uri": 1}, "has_handler": True}),
                "mcp_template_without_handler": _c3_cap_err("mcp.server.register", {"kind": "template", "descriptor": {"uriTemplate": "file:///{id}"}, "has_handler": False}),
                "mcp_prompt_without_handler": _c3_cap_err("mcp.server.register", {"kind": "prompt", "descriptor": {"name": "greet"}, "has_handler": False}),
                "a2a_endpoint_without_handler": _c3_cap_err("a2a.endpoint.register", {"handle": def_a2a, "name": "worker", "has_handler": False}),
            },
        }
        for h in [def_mb, z_mb, def_a2a, z_cap_a2a, z_hist_a2a]:
            invoke("handle.close", {"handle": h})

    workflow_results = None
    if kind in ("persistence_diagnostics", "approval_resume_session", "durable_workflow_methods"):
        workflow_results = facade_method_results(kind)
    if kind.startswith("facade_surface_"):
        workflow_results = facade_surface_results(kind)
    if kind in (
        "persistence_write_diagnostics",
        "snapshot_payload_validation",
        "persistence_db_path",
        "tool_openai_tool",
        "mailbox_stats_fields",
        "approval_resume_session_settle",
        "skills_bind_tool",
        "data_policy_engine",
        "policy_rule_json",
    ):
        workflow_results = restored_surface_results(kind)
    if kind in (
        "metrics_interceptor_facade",
        "otel_interceptor_facade",
        "mcp_client_facade",
        "mcp_tool_set_facade",
        "model_providers_facade",
    ):
        workflow_results = observability_mcp_facade_results(test_case)
    if kind == "approval_resume_rust_helpers":
        store_handle = _c3_str(invoke("persistence.create", {}).get("handle"))

        def _c3_approval_resume():
            history = invoke(
                "approval.resume.history",
                {
                    "history": [{"role": "assistant", "content": "seed"}],
                    "warning": "[ENVIRONMENT DRIFT WARNING: 1 files modified.]",
                    "actions": [
                        {"id": "call_success", "name": "write", "arguments": {}},
                        {"id": "call_missing", "name": "missing_tool", "arguments": {}},
                    ],
                    "action_results": [{"id": "call_success", "content": "written"}],
                },
            ).get("history")
            statuses = {}
            failed_claim_token = ""
            for snapshot_id, action_id, outcome in [
                ("conformance-approval-completed", "call_complete", "completed"),
                ("conformance-approval-failed", "call_fail", "failed"),
            ]:
                invoke(
                    "persistence.snapshot.save",
                    {
                        "handle": store_handle, "snapshot_id": snapshot_id, "updated_at": 1.0,
                        "payload": {
                            "snapshot_id": snapshot_id, "status": "pending_approval", "trace_id": "tr_conformance",
                            "step_index": 0, "history_json": "[]",
                            "pending_actions_json": _c3_rust_json([{"id": action_id, "name": "write", "arguments": {}}]),
                        },
                    },
                )
                begun = invoke(
                    "approval.resume.begin",
                    {"handle": store_handle, "snapshot_id": snapshot_id, "approved": True},
                )
                claim_token = _c3_str(begun.get("claim_token"))
                if outcome == "failed":
                    failed_claim_token = claim_token
                invoke(
                    "approval.resume.settle",
                    {"handle": store_handle, "snapshot_id": snapshot_id, "claim_token": claim_token, "outcome": outcome},
                )
                statuses[snapshot_id] = _c3_at(invoke(
                    "persistence.snapshot.get_resume_claim",
                    {"handle": store_handle, "snapshot_id": snapshot_id},
                ), "claim", "status")
            duplicate_rejected = _c3_is_err(
                "approval.resume.settle",
                {
                    "handle": store_handle, "snapshot_id": "conformance-approval-failed",
                    "claim_token": failed_claim_token, "outcome": "failed",
                },
            )
            contents = [item.get("content") for item in history]
            tool_ids = [item.get("tool_call_id") if isinstance(item.get("tool_call_id"), str) else "" for item in history]
            progress_id = "conformance-approval-progress"
            invoke(
                "persistence.snapshot.save",
                {
                    "handle": store_handle, "snapshot_id": progress_id, "updated_at": 1.0,
                    "payload": {"snapshot_id": progress_id, "status": "pending_approval", "trace_id": "tr_conformance",
                                "step_index": 0, "history_json": "[]", "pending_actions_json": "[{\"id\":\"call-progress\",\"name\":\"write\",\"arguments\":{}}]"},
                },
            )
            progress_begin = invoke(
                "approval.resume.begin",
                {"handle": store_handle, "snapshot_id": progress_id, "approved": True},
            )
            progress_saved = invoke(
                "approval.resume.save_progress",
                {
                    "handle": store_handle, "snapshot_id": progress_id,
                    "expected_revision": progress_begin.get("revision"), "claim_token": progress_begin.get("claim_token"),
                    "approved": True, "history": history,
                },
            )
            progress_persisted = invoke(
                "persistence.snapshot.get",
                {"handle": store_handle, "snapshot_id": progress_id},
            ).get("payload")
            return {
                "history_contents": contents, "history_tool_ids": tool_ids,
                "completed_settled": statuses["conformance-approval-completed"] == "completed",
                "failed_settled": statuses["conformance-approval-failed"] == "uncertain",
                "duplicate_settlement_rejected": duplicate_rejected,
                "completed_claim_status": statuses["conformance-approval-completed"],
                "failed_claim_status": statuses["conformance-approval-failed"],
                "progress_snapshot_matches_persisted": progress_saved.get("snapshot") == progress_persisted,
                "progress_revision": progress_saved.get("revision"),
            }

        try:
            _c3_result = _c3_approval_resume()
        finally:
            invoke("handle.close", {"handle": store_handle})
        workflow_results = _c3_result
    if kind == "workflow_adapter":
        rows = {}
        rows_lock = threading.Lock()

        def _c3_adapter(_c3_request, _cancel):
            _c3_request = wire(_c3_request)
            method = _c3_str(_c3_at(_c3_request, "method"))
            payload = _c3_at(_c3_request, "arguments")
            key = "{}/{}/{}".format(
                _c3_str(_c3_at(payload, "workflow_id")),
                _c3_str(_c3_at(payload, "step_name")),
                _c3_str(_c3_at(payload, "step_key")),
            )
            with rows_lock:
                if method == "get_step_result":
                    return rows[key] if key in rows else _c3_at(payload, "absent")
                if method == "claim_workflow_step":
                    if key in rows:
                        return False
                    row = dict(payload)
                    row["status"] = "running"
                    row["input"] = _c3_at(payload, "input_payload")
                    rows[key] = row
                    return True
                if method == "save_step_result":
                    row = dict(payload)
                    row["input"] = _c3_at(payload, "input_payload")
                    row["output"] = _c3_at(payload, "output_payload")
                    rows[key] = row
                    return _c3_at(payload, "absent")
                raise IshError(f"unknown workflow adapter callback {method}", "host_callback_failed")

        adapter = StorageHandler.blocking(_c3_adapter)
        adapter_store = client().open_persistence_connector(
            typed(PersistenceOpenConnectorRequest, {"mode": "Memory", "workflow_adapter": True,
                                                    "connector_methods": ["get_step_result", "claim_workflow_step", "save_step_result"]}),
            adapter,
            None,
        )
        _c3_handle = adapter_store.handle_id()
        _c3_request = {"handle": _c3_handle, "workflow_id": "adapter-workflow", "step_name": "work",
                   "step_key": "fixed", "input": {"value": 1}}
        prepared = invoke("workflow.callback_step.prepare", dict(_c3_request))
        if prepared.get("status") != "execute":
            raise InvokeError("callback adapter did not claim the step")
        finished = invoke(
            "workflow.callback_step.finish",
            {"handle": _c3_handle,
             "workflow_id": "adapter-workflow", "step_name": "work", "step_key": "fixed",
             "input": {"value": 1}, "status": "completed", "output": {"answer": 42}},
        )
        replay = invoke("workflow.callback_step.prepare", _c3_request)
        invoke("handle.close", {"handle": _c3_handle})
        workflow_results = {"first": finished.get("output"), "replay": replay.get("output"), "callback_count": 1}
    if kind == "workflow_callback_step_lifecycle":
        _c3_handle = _c3_str(invoke("persistence.create", {"mode": "Memory"}).get("handle"))
        _c3_input = {"value": 1}
        _c3_request = {
            "handle": _c3_handle,
            "workflow_id": "conformance-callback-lifecycle",
            "step_name": "callback_lifecycle",
            "step_key": "callback-lifecycle-key",
            "input": _c3_input,
            "requires_approval": True,
            "retries": 1,
            "backoff_seconds": 0.0,
        }
        _c3_state = WorkflowCallbackStepProbeState()

        def _c3_call(_c3_request):
            workflow = DurableWorkflow.borrow(client(), handle_text(_c3_request), DurableWorkflowOptions())
            try:
                typed_request = typed(WorkflowCallbackStepRunRequest, _c3_request)
            except IshError as error:
                raise InvokeError.from_error(error) from error
            try:
                return to_json(workflow.run_host_step(typed_request, workflow_callback_step_probe(_c3_state), None))
            except IshError as error:
                raise InvokeError(error.message) from error

        pending = _c3_call(_c3_request)
        if pending.get("status") != "pending_approval":
            raise InvokeError("callback step did not pause for approval")
        snapshot_id = _c3_str(pending.get("snapshot_id"))
        invoke("workflow.approve", {"handle": _c3_handle, "snapshot_id": snapshot_id})
        _c3_request["requires_approval"] = True
        resumed = _c3_call(_c3_request)
        replay = _c3_call(_c3_request)
        workflow_results = {
            "pending_status": pending.get("status"),
            "callback_count_at_pause": 0,
            "resumed_output": resumed.get("output"),
            "replay_output": replay.get("output"),
            "callback_count_after_replay": _c3_state.calls,
            "final_status": replay.get("status"),
        }
        invoke("handle.close", {"handle": _c3_handle})
    if kind == "workflow_approval_resume":
        ph = _c3_str(invoke("persistence.create", {}).get("handle"))
        _c3_input = {"invoice": "INV-42"}
        cb_count = 0
        prep1 = invoke(
            "workflow.callback_step.prepare",
            {
                "handle": ph,
                "workflow_id": "conformance-approval-workflow",
                "step_name": "approve_invoice",
                "step_key": "conformance-approval-step",
                "input": _c3_input,
                "requires_approval": True,
            },
        )
        if prep1.get("status") != "pending_approval":
            raise InvokeError("workflow step did not pause for approval")
        snapshot_id = _c3_str(prep1.get("snapshot_id"))
        steps1 = invoke(
            "persistence.workflow.steps",
            {"handle": ph, "workflow_id": "conformance-approval-workflow"},
        ).get("steps")
        steps1 = list(steps1) if isinstance(steps1, list) else []
        pending = next((s for s in steps1 if s.get("snapshot_id") == snapshot_id), None)
        paused_count = cb_count

        invoke("workflow.approve", {"handle": ph, "snapshot_id": snapshot_id})

        def _c3_run_host_step(step_key):
            nonlocal cb_count
            p = invoke(
                "workflow.callback_step.prepare",
                {
                    "handle": ph,
                    "workflow_id": "conformance-approval-workflow",
                    "step_name": "approve_invoice",
                    "step_key": step_key,
                    "input": _c3_input,
                    "requires_approval": True,
                },
            )
            if p.get("status") == "replay":
                return p.get("output")
            started = time.perf_counter()
            cb_count += 1
            output = {"invoice": _c3_input["invoice"], "decision": "approved"}
            fin = invoke(
                "workflow.callback_step.finish",
                {
                    "handle": ph,
                    "workflow_id": "conformance-approval-workflow",
                    "step_name": "approve_invoice",
                    "step_key": step_key,
                    "input": _c3_input,
                    "status": "completed",
                    "output": output,
                    "duration_ms": (time.perf_counter() - started) * 1000.0,
                },
            )
            return fin.get("output")

        resumed = _c3_run_host_step("conformance-approval-step")
        replayed = _c3_run_host_step("conformance-approval-step")
        steps2 = invoke(
            "persistence.workflow.steps",
            {"handle": ph, "workflow_id": "conformance-approval-workflow"},
        ).get("steps")
        steps2 = list(steps2) if isinstance(steps2, list) else []
        final_step = next((s for s in reversed(steps2) if s.get("step_name") == "approve_invoice"), None)

        workflow_results = {
            "pending_status": _c3_at(pending, "status"),
            "callback_count_at_pause": paused_count,
            "resumed_output": resumed,
            "replay_output": replayed,
            "callback_count_after_replay": cb_count,
            "final_status": _c3_at(final_step, "status"),
        }
        invoke("handle.close", {"handle": ph})
    elif kind == "workflow_implicit_positions":
        store = invoke("persistence.create", {"mode": "Memory"}).get("handle")
        workflow_id = "implicit-position-workflow"
        step_name = "repeat_same"
        _c3_input = {"args": [{"value": "same"}], "kwargs": {}}
        calls = 0
        for _ in range(2):
            _c3_handle = invoke("workflow.positions.create", {}).get("handle")
            for key in [None, "explicit-key", None]:
                if key is not None:
                    step_key = key
                else:
                    position = invoke(
                        "workflow.positions.next",
                        {"handle": _c3_handle, "step_name": step_name},
                    ).get("position")
                    step_key = invoke(
                        "workflow.step_key",
                        {"step_name": step_name, "position": position, "input": _c3_input},
                    ).get("step_key")
                _c3_request = {
                    "handle": store, "workflow_id": workflow_id, "step_name": step_name,
                    "step_key": step_key, "input": _c3_input,
                }
                prepared = invoke("workflow.callback_step.prepare", dict(_c3_request))
                if prepared.get("status") != "replay":
                    calls += 1
                    _c3_request["status"] = "completed"
                    _c3_request["output"] = _c3_input["args"][0]
                    invoke("workflow.callback_step.finish", _c3_request)
            invoke("handle.close", {"handle": _c3_handle})
        snapshots = invoke(
            "persistence.workflow.steps",
            {"handle": store, "workflow_id": workflow_id},
        )
        step_keys = sorted({step.get("step_key") for step in (snapshots.get("steps") or []) if isinstance(step.get("step_key"), str)})
        workflow_results = {"step_keys": step_keys, "callback_count": calls}
        invoke("handle.close", {"handle": store})
    elif kind == "workflow_approval_reject":
        ph = _c3_str(invoke("persistence.create", {}).get("handle"))
        prep = invoke(
            "workflow.callback_step.prepare",
            {
                "handle": ph,
                "workflow_id": "conformance-reject-workflow",
                "step_name": "reject_publish",
                "step_key": "conformance-reject-step",
                "input": {"draft": "hello"},
                "requires_approval": True,
            },
        )
        sid = _c3_str(prep.get("snapshot_id"))
        steps1 = invoke(
            "persistence.workflow.steps",
            {"handle": ph, "workflow_id": "conformance-reject-workflow"},
        ).get("steps")
        steps1 = list(steps1) if isinstance(steps1, list) else []
        pending = next((s for s in steps1 if s.get("snapshot_id") == sid), None)
        invoke(
            "workflow.reject",
            {"handle": ph, "snapshot_id": sid, "feedback": "policy denied"},
        )
        steps2 = invoke(
            "persistence.workflow.steps",
            {"handle": ph, "workflow_id": "conformance-reject-workflow"},
        ).get("steps")
        steps2 = list(steps2) if isinstance(steps2, list) else []
        final_step = next((s for s in steps2 if s.get("snapshot_id") == sid), None)
        workflow_results = {
            "pending_status": _c3_at(pending, "status"),
            "final_status": _c3_at(final_step, "status"),
            "feedback": _c3_at(final_step, "error"),
            "callback_count": 0,
        }
        invoke("handle.close", {"handle": ph})
    elif kind == "workflow_subagent_portable_ops":
        can = invoke(
            "subagent.task.normalize",
            {"arguments": {"subagent_name": "reviewer", "prompt": "Review invoice_data", "context": "source note"}},
        )
        ali = invoke(
            "subagent.task.normalize",
            {"arguments": {"subagent_type": "reviewer", "description": "Review invoice_data", "context": "source note"}},
        )
        prep = invoke(
            "subagent.task.prepare",
            {
                "prompt": "Review invoice_data",
                "source_data": [
                    {"key": "invoice_data", "value": "Invoice total 42"},
                    {"key": "private_notes", "value": "do not expose"},
                ],
                "pass_by_reference": True,
            },
        )
        allowed = invoke(
            "subagent.guard.check",
            {"target_agent": "reviewer", "depth": 0, "chain": [], "max_depth": 2},
        )
        blocked = invoke(
            "subagent.guard.check",
            {"target_agent": "auditor", "depth": 2, "chain": ["reviewer", "verifier"], "max_depth": 2},
        )
        def_retry = invoke("workflow.retry_policy", {"retries": 0, "failed_attempt": 1})
        ovr_retry = invoke(
            "workflow.retry_policy",
            {"retries": 2, "backoff_seconds": 1.25, "backoff_factor": 3, "failed_attempt": 1},
        )
        k1 = invoke(
            "workflow.step_key",
            {"step_name": "charge", "position": 0, "input": {"a": 1, "b": 2}},
        ).get("step_key")
        k2 = invoke(
            "workflow.step_key",
            {"step_name": "charge", "position": 0, "input": {"b": 2, "a": 1}},
        ).get("step_key")
        decisions = {
            "completed_same_input": invoke("workflow.step_decision", {"status": "completed", "stored_input": {"amount": 10}, "stored_output": {"receipt": "r1"}, "input": {"amount": 10}}).get("decision"),
            "running": invoke("workflow.step_decision", {"status": "running", "input": {"amount": 10}}).get("decision"),
            "approval_required": invoke("workflow.step_decision", {"input": {"amount": 10}, "requires_approval": True}).get("decision"),
            "default": invoke("workflow.step_decision", {"input": {"amount": 10}}).get("decision"),
        }
        task_aliases_match = all(can.get(k) == ali.get(k) for k in ["subagent_name", "prompt", "context"])
        prep_source = prep.get("source_data")
        workflow_results = {
            "task_aliases_match": task_aliases_match,
            "prepared_context_keys": prep.get("context_keys"),
            "prepared_reference_marker": "[Context Reference]" in _c3_str(prep.get("prompt")),
            "unrelated_source_excluded": not (isinstance(prep_source, dict) and "private_notes" in prep_source),
            "recursion_allowed": allowed.get("allowed"),
            "depth_guard_reason": blocked.get("reason"),
            "retry_default_max_attempts": def_retry.get("max_attempts"),
            "retry_default_has_no_retry_delay": def_retry.get("delay_after_failure") is None,
            "retry_override_max_attempts": ovr_retry.get("max_attempts"),
            "retry_override_first_delay_seconds": ovr_retry.get("delay_after_failure"),
            "replay_keys_canonical_json_equal": k1 == k2,
            "step_decisions": decisions,
        }
    elif kind == "subagent_config_validation":
        def _c3_probe_err(definition):
            sub = {"name": "reviewer"}
            if isinstance(definition, dict):
                for k, v in definition.items():
                    sub[k] = v
            try:
                invoke(
                    "agent.run",
                    {
                        "agent_name": "validation-probe",
                        "model": {"provider": "openai_chat", "name": "gpt-4.1", "base_url": mock_url, "api_key": "conformance-test-key"},
                        "system_prompt": "Validate subagent configuration.",
                        "user_prompt": "Probe.",
                        "subagents": [sub],
                    },
                )
            except InvokeError as e:
                return e.message
            return ""

        workflow_results = {
            "max_turns_zero_rejected": "max_turns must be a positive integer" in _c3_probe_err({"max_turns": 0}),
            "max_depth_negative_rejected": "max_depth must be a non-negative integer" in _c3_probe_err({"max_depth": -1}),
            "pass_by_reference_type_rejected": "pass_by_reference must be a boolean" in _c3_probe_err({"pass_by_reference": "yes"}),
            "return_direct_type_rejected": "return_direct must be a boolean" in _c3_probe_err({"return_direct": 1}),
            "unknown_tool_rejected": "unknown tool 'missing'" in _c3_probe_err({"tools": ["missing"]}),
            "task_tool_rejected": "cannot use 'task' as a regular tool" in _c3_probe_err({"tools": ["task"]}),
        }

    # ---- python_case_4: run_case from 'evaluation_results' through the final result object ----

    def _ptr(value, *path):
        """Rust `value[a][b]...` on a serde_json Value: JSON null (None) when a key or index is missing."""
        for step in path:
            if isinstance(step, int):
                if isinstance(value, list) and 0 <= step < len(value):
                    value = value[step]
                else:
                    return None
            elif isinstance(value, dict):
                value = value.get(step)
            else:
                return None
        return value

    def _get(value, key, default=None):
        """Rust `value.get(key).cloned().unwrap_or(default)`: a present key keeps its value, even null."""
        if isinstance(value, dict) and key in value:
            return value[key]
        return default

    def _str(value, default=""):
        return value if isinstance(value, str) else default

    def _bool(value, default=False):
        return value if isinstance(value, bool) else default

    def _u64(value, default=0):
        return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else default

    def _is_int(value, expected):
        return isinstance(value, int) and not isinstance(value, bool) and value == expected

    def _len(value):
        """Rust `value.as_array().map(|v| v.len()).unwrap_or(0)`."""
        return len(value) if isinstance(value, list) else 0

    def _is_ok(op, payload):
        try:
            invoke(op, payload)
            return True
        except InvokeError:
            return False

    def _to_string(value):
        """serde_json::to_string: compact JSON."""
        return json.dumps(value, separators=(",", ":"), ensure_ascii=False)

    evaluation_results = None
    if kind == "evaluation_artifact":
        cases = [
            {"id": "good", "input": "q1", "tags": ["quality", "answer"], "observed": {"content": "Answer 42", "history": [], "duration_ms": 2, "total_tokens": 5, "total_cost_usd": 0}, "expected": {"expected_output_contains": "42"}},
            {"id": "bad", "input": "q2", "tags": ["quality"], "observed": {"content": "No answer", "history": [], "duration_ms": 3, "total_tokens": 8, "total_cost_usd": 0}, "expected": {"expected_output_contains": "42"}},
        ]
        artifact = invoke("eval.suite", {"cases": cases})
        by_tag = invoke("eval.aggregate_by_tag", {"artifact": artifact})
        gate = invoke(
            "eval.quality_gate",
            {"artifact": artifact, "policy": {"min_pass_rate_pct": 50, "max_total_tokens": 20}},
        )
        replayed = _ptr(invoke("eval.replay_artifact", {"artifact": artifact}), "artifact")
        parsed_jsonl = invoke(
            "eval.parse_jsonl",
            {"text": "# case\n{\"id\":\"jsonl\",\"input\":\"probe\"}\n"},
        )
        scoreboard = invoke(
            "eval.format_scoreboard",
            {"suite": {"passed": 1, "total": 1, "accuracy_pct": 100.0, "avg_duration_ms": 2.5, "total_tokens": 5, "results": [{"case_id": "jsonl", "passed": True, "turns": 1, "duration_ms": 2.5, "tokens": 5, "tools_called": [], "failure_reasons": []}]}},
        )
        diff = invoke(
            "eval.diff",
            {
                "before_artifact_json": _to_string(artifact),
                "after_artifact_json": _to_string(artifact),
            },
        )
        ph = _str(_ptr(invoke("persistence.create", {}), "handle"))
        tampered_artifact = json.loads(json.dumps(artifact))
        tampered_artifact["source_cases"][0]["observed"]["content"] = "tampered after capture"
        tampered_diff_rejected = not _is_ok(
            "eval.diff",
            {
                "before_artifact_json": _to_string(artifact),
                "after_artifact_json": _to_string(tampered_artifact),
            },
        )
        tampered_run_save_rejected = not _is_ok(
            "eval.run.save",
            {
                "handle": ph,
                "run_id": "conformance-eval-tampered-run",
                "artifact_json": _to_string(tampered_artifact),
            },
        )
        invoke(
            "eval.run.save",
            {
                "handle": ph,
                "run_id": "conformance-eval-run",
                "artifact_json": _to_string(artifact),
            },
        )
        saved_raw = invoke(
            "eval.run.get",
            {"handle": ph, "run_id": "conformance-eval-run"},
        )

        def _parse_or_null(text):
            try:
                return json.loads(text)
            except ValueError:
                return None

        if isinstance(_get(_get(saved_raw, "run"), "artifact_json"), str):
            saved_artifact = _parse_or_null(saved_raw["run"]["artifact_json"])
        elif isinstance(_get(saved_raw, "artifact_json"), str):
            saved_artifact = _parse_or_null(saved_raw["artifact_json"])
        else:
            saved_artifact = _get(saved_raw, "run")
        saved_runs = _ptr(invoke("eval.run.list", {"handle": ph}), "runs")
        saved_runs = list(saved_runs) if isinstance(saved_runs, list) else []
        suite_finalization = invoke(
            "eval.suite",
            {
                "cases": [
                    {"id": "first", "input": "one", "expected_output_contains": "1"},
                    {"id": "second", "input": "two", "expected_output_contains": "2"},
                ],
                "captures": [
                    {"id": "second", "observed": {"content": "2", "history": [], "duration_ms": 2}},
                    {"id": "first", "observed": {"content": "1", "history": [], "duration_ms": 1}},
                ],
                "capture_artifact": True, "capture_inputs": False,
            },
        )
        groups = _ptr(by_tag, "groups")
        tag_names = sorted(
            g["tag"] for g in (groups if isinstance(groups, list) else []) if isinstance(_ptr(g, "tag"), str)
        )

        evaluation_results = {
            "artifact_version": _ptr(artifact, "artifact_version"),
            "total": _ptr(artifact, "aggregate", "total"),
            "passed": _ptr(artifact, "aggregate", "passed"),
            "failed": _ptr(artifact, "aggregate", "failed"),
            "accuracy_pct": _ptr(artifact, "aggregate", "accuracy_pct"),
            "total_tokens": _ptr(artifact, "aggregate", "total_tokens"),
            "tag_count": _ptr(by_tag, "tag_count"),
            "tag_names": tag_names,
            "quality_gate_passed": _ptr(gate, "passed"),
            "quality_gate_failed_case_ids": _ptr(gate, "failed_case_ids"),
            "replay_matches": _ptr(replayed, "input_sha256") == _ptr(artifact, "input_sha256") and _ptr(replayed, "report_sha256") == _ptr(artifact, "report_sha256"),
            "jsonl_case_count": _len(_ptr(parsed_jsonl, "cases")),
            "scoreboard": _ptr(scoreboard, "scoreboard"),
            "diff_unchanged": _ptr(diff, "unchanged"),
            "diff_changed_count": _len(_ptr(diff, "changed")),
            "tampered_diff_rejected": tampered_diff_rejected,
            "tampered_run_save_rejected": tampered_run_save_rejected,
            "saved_run_matches": _ptr(saved_artifact, "report_sha256") == _ptr(artifact, "report_sha256") and _ptr(saved_artifact, "input_sha256") == _ptr(artifact, "input_sha256"),
            "saved_run_count": len(saved_runs),
            "suite_finalization_order_matches": _ptr(suite_finalization, "results", 0, "case_id") == "first"
            and _ptr(suite_finalization, "results", 1, "case_id") == "second"
            and _ptr(suite_finalization, "artifact", "source_cases", 0, "id") == "first"
            and _ptr(suite_finalization, "artifact", "source_cases", 1, "id") == "second",
        }
        invoke("handle.close", {"handle": ph})

    persistence_results = None
    if _bool(_get(test_case, "persistence_claim")):
        ph = _str(_ptr(invoke("persistence.create", {}), "handle"))
        intent = {
            "intent_id": "conformance-irreversible-claim",
            "step_id": "step-51",
            "idempotency_key": "conformance-key-51",
            "tool_name": "charge_card",
            "arguments_json": "{\"amount\":51}",
            "capability_tier": "Neither",
            "status": "PendingIntent",
            "created_at": 1,
            "updated_at": 1,
        }
        first_claim = invoke(
            "persistence.intent.claim_irreversible",
            {"handle": ph, "intent": intent},
        )
        comp_res = "{\"receipt\":\"RCPT-51\"}"
        invoke(
            "persistence.intent.update",
            {"handle": ph, "intent_id": "conformance-irreversible-claim", "status": "Completed", "result_json": comp_res},
        )
        replay_intent = dict(intent)
        replay_intent["status"] = "Completed"
        replay_intent["updated_at"] = 2
        replay_intent["result_json"] = comp_res
        completed_replay = invoke(
            "persistence.intent.claim_irreversible",
            {"handle": ph, "intent": replay_intent},
        )
        invoke(
            "persistence.trace.start",
            {"handle": ph, "trace_id": "default-trace", "agent_name": "agent", "input_prompt": ""},
        )
        invoke(
            "persistence.trace.finish",
            {"handle": ph, "trace_id": "default-trace", "status": "completed"},
        )
        trace_defs = _ptr(invoke(
            "persistence.trace.list",
            {"handle": ph, "limit": 100},
        ), "traces", 0)
        invoke(
            "persistence.span.log",
            {"handle": ph, "span_id": "child-span", "trace_id": "default-trace", "name": "child", "entity_type": "tool", "parent_span_id": "parent-span", "output": {"ok": True}, "duration_ms": 1},
        )
        span_parent_id = _ptr(invoke(
            "persistence.span.list",
            {"handle": ph, "trace_id": "default-trace"},
        ), "spans", 0, "parent_span_id")
        invoke(
            "persistence.snapshot.save",
            {"handle": ph, "snapshot_id": "shared-snapshot", "payload": {"value": [1, True], "nested": {"format": "json"}}},
        )
        restored_snap = invoke(
            "persistence.snapshot.get",
            {"handle": ph, "snapshot_id": "shared-snapshot"},
        )
        snap_rt = (
            _is_int(_ptr(restored_snap, "payload", "value", 0), 1)
            and _ptr(restored_snap, "payload", "value", 1) is True
            and _ptr(restored_snap, "payload", "nested", "format") == "json"
        )
        invoke(
            "persistence.session.save_message",
            {"handle": ph, "session_id": "shared-session", "role": "assistant", "content": "session-value", "name": "session-agent"},
        )
        sess_msgs = _ptr(invoke(
            "persistence.session.get_messages",
            {"handle": ph, "session_id": "shared-session"},
        ), "messages")
        sess_msgs = list(sess_msgs) if isinstance(sess_msgs, list) else []
        sess_rt = (
            len(sess_msgs) == 1
            and _ptr(sess_msgs, 0, "role") == "assistant"
            and _ptr(sess_msgs, 0, "content") == "session-value"
            and _ptr(sess_msgs, 0, "name") == "session-agent"
        )
        invoke(
            "persistence.step.save",
            {"handle": ph, "snapshot_id": "shared-step", "workflow_id": "shared-workflow", "step_name": "persist", "step_key": "key", "input": {"source": "test"}, "output": {"ok": True}, "duration_ms": 7},
        )
        restored_step = _ptr(invoke(
            "persistence.step.get",
            {"handle": ph, "snapshot_id": "shared-step"},
        ), "step")
        wf_step_rt = (
            restored_step is not None
            and _ptr(restored_step, "workflow_id") == "shared-workflow"
            and _ptr(restored_step, "step_name") == "persist"
            and _ptr(restored_step, "step_key") == "key"
            and _ptr(restored_step, "input", "source") == "test"
            and _ptr(restored_step, "output", "ok") is True
            and _ptr(restored_step, "status") == "completed"
        )
        invoke(
            "persistence.snapshot.save",
            {"handle": ph, "snapshot_id": "claimed-snapshot", "payload": {"snapshot_id": "claimed-snapshot", "value": 1}},
        )
        claim_rev = _u64(_ptr(invoke(
            "persistence.snapshot.get",
            {"handle": ph, "snapshot_id": "claimed-snapshot"},
        ), "revision"))
        owned = _bool(_ptr(invoke(
            "persistence.snapshot.claim_resume",
            {"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claim_rev, "claim_token": "conformance-claim"},
        ), "claimed"))
        if not owned:
            raise InvokeError("could not claim snapshot for conformance write")
        snap_claim_ok = invoke(
            "persistence.snapshot.save_claimed",
            {"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claim_rev, "claim_token": "conformance-claim", "payload": {"snapshot_id": "claimed-snapshot", "value": 2}, "updated_at": 1700000001},
        )
        snap_claim_conf = invoke(
            "persistence.snapshot.save_claimed",
            {"handle": ph, "snapshot_id": "claimed-snapshot", "expected_revision": claim_rev, "claim_token": "conformance-claim", "payload": {"snapshot_id": "claimed-snapshot", "value": 3}, "updated_at": 1700000002},
        )
        for idx in range(25):
            invoke(
                "persistence.step.save",
                {"handle": ph, "workflow_id": f"default-workflow-{idx}", "step_name": "step", "input": {}, "output": {}},
            )
        wf_defs = _ptr(invoke(
            "persistence.workflow.list",
            {"handle": ph, "limit": 100},
        ), "workflows")
        wf_defs = list(wf_defs) if isinstance(wf_defs, list) else []
        shape_keys = sorted(wf_defs[0].keys()) if isinstance(wf_defs[0], dict) else []
        invoke("handle.close", {"handle": ph})
        closed_rej = not _is_ok(
            "persistence.trace.list",
            {"handle": ph, "limit": 100},
        )

        persistence_results = {
            "first_claim": first_claim,
            "completed_replay": completed_replay,
            "trace_defaults": {"agent_name": _ptr(trace_defs, "agent_name"), "input_prompt": _ptr(trace_defs, "input_prompt"), "status": _ptr(trace_defs, "status")},
            "workflow_default_count": len(wf_defs),
            "span_parent_id": span_parent_id,
            "snapshot_round_trip": snap_rt,
            "session_round_trip": sess_rt,
            "workflow_step_round_trip": wf_step_rt,
            "snapshot_claim_success": snap_claim_ok,
            "snapshot_claim_conflict": snap_claim_conf,
            "workflow_default_shape_keys": shape_keys,
            "closed_rejects_operations": closed_rej,
        }

    persistence_limit_results = None
    if _bool(_get(test_case, "persistence_limits")):
        def_h = _str(_ptr(invoke("persistence.create", {"mode": "Memory"}), "handle"))
        z_h = _str(_ptr(invoke(
            "persistence.create",
            {"mode": "Memory", "capacity": 0},
        ), "handle"))
        invoke(
            "persistence.trace.start",
            {"handle": def_h, "trace_id": "limit-trace", "agent_name": "agent", "input_prompt": ""},
        )
        invoke(
            "persistence.trace.finish",
            {"handle": def_h, "trace_id": "limit-trace", "status": "completed"},
        )
        invoke(
            "persistence.step.save",
            {"handle": def_h, "workflow_id": "limit-workflow", "step_name": "step", "snapshot_id": "limit-snapshot", "input": {}, "output": {}},
        )
        inv_errs = {}

        def cap_err(op, pl):
            try:
                invoke(op, pl)
                return None
            except InvokeError as e:
                return e.message

        for label, val in [("negative", -1), ("fractional", 1.5)]:
            inv_errs[f"capacity_{label}"] = cap_err(
                "persistence.create",
                {"mode": "Memory", "capacity": val},
            )
            inv_errs[f"trace_limit_{label}"] = cap_err(
                "persistence.trace.list",
                {"handle": def_h, "limit": val},
            )
            inv_errs[f"workflow_limit_{label}"] = cap_err(
                "persistence.workflow.list",
                {"handle": def_h, "limit": val},
            )
        def_cap = _ptr(invoke("persistence.ring_buffer_stats", {"handle": def_h}), "capacity")
        z_cap = _ptr(invoke("persistence.ring_buffer_stats", {"handle": z_h}), "capacity")
        def_tl = _len(_ptr(invoke(
            "persistence.trace.list",
            {"handle": def_h, "limit": 100},
        ), "traces"))
        z_tl = _len(_ptr(invoke(
            "persistence.trace.list",
            {"handle": def_h, "limit": 0},
        ), "traces"))
        def_wl = _len(_ptr(invoke(
            "persistence.workflow.list",
            {"handle": def_h, "limit": 100},
        ), "workflows"))
        z_wl = _len(_ptr(invoke(
            "persistence.workflow.list",
            {"handle": def_h, "limit": 0},
        ), "workflows"))
        invoke("handle.close", {"handle": def_h})
        invoke("handle.close", {"handle": z_h})
        telemetry_handle = _str(_ptr(invoke("persistence.create", {"mode": "Memory"}), "handle"))

        def telemetry_op(extra):
            request = {"handle": telemetry_handle}
            for key, value in (extra if isinstance(extra, dict) else {}).items():
                request[key] = value
            return invoke("persistence.telemetry", request)

        telemetry_op({"action": "configure", "diagnostic_capacity": 2})
        for index in range(1, 4):
            telemetry_op({"action": "record_diagnostic", "operation": "write",
                          "error_type": "IOError", "message": f"failure-{index}",
                          "timestamp": float(index)})
            telemetry_op({"action": "record_latency", "elapsed_ms": float(index * 10)})
        telemetry_rows = _ptr(telemetry_op({"action": "diagnostics"}), "diagnostics")
        telemetry_messages = [
            _str(_ptr(row, "message")) for row in (telemetry_rows if isinstance(telemetry_rows, list) else [])
        ]
        telemetry_latency = telemetry_op({"action": "latency_percentiles"})
        telemetry_op({"action": "clear_diagnostics"})
        telemetry_after = _ptr(telemetry_op({"action": "diagnostics"}), "diagnostics")
        telemetry_cleared = len(telemetry_after) == 0 if isinstance(telemetry_after, list) else True
        try:
            telemetry_op({"action": "configure", "diagnostic_capacity": 0})
            telemetry_rejected = False
        except InvokeError:
            telemetry_rejected = True
        invoke("handle.close", {"handle": telemetry_handle})
        persistence_limit_results = {
            "default_capacity": def_cap,
            "zero_capacity": z_cap,
            "default_trace_limit_count": def_tl,
            "zero_trace_limit_count": z_tl,
            "default_workflow_limit_count": def_wl,
            "zero_workflow_limit_count": z_wl,
            "invalid_errors": inv_errs,
            "telemetry": {"fifo_messages": telemetry_messages, "latency": telemetry_latency, "cleared": telemetry_cleared, "invalid_capacity_rejected": telemetry_rejected},
        }

    http_server_policy_results = None
    if kind == "http_server_policy":
        def norm_route(method, target, body):
            v = invoke(
                "server.route",
                {"method": method, "target": target, "body": body, "accept": ""},
            )
            return {
                "action": _ptr(v, "action"),
                "prompt": _get(v, "prompt"),
                "ndjson": _bool(_get(v, "ndjson")),
                "topic": _get(v, "topic"),
                "snapshot_id": _get(v, "snapshot_id"),
                "approved": _bool(_get(v, "approved")),
                "feedback": _get(v, "feedback"),
                "path": _get(v, "path"),
            }

        def norm_val(auth, tok, cl, maxb, te, has_cl):
            v = invoke(
                "server.validate_request",
                {"authorization": auth, "auth_token": tok, "content_length": cl, "max_body_bytes": maxb, "transfer_encoding": te, "has_content_length": has_cl},
            )
            return {
                "allowed": _ptr(v, "allowed"),
                "status": _ptr(v, "status"),
                "error": _get(v, "error"),
            }

        outcomes = [
            {"outcome": "ok", "data": {"ok": True}},
            {"outcome": "approval_required", "snapshot_id": "s1", "reason": "review", "action": {"tool": "write"}},
            {"outcome": "unauthorized"},
            {"outcome": "bad_request", "error": "no"},
            {"outcome": "timeout"},
            {"outcome": "request_too_large"},
            {"outcome": "not_found", "path": "/missing"},
            {"outcome": "lookup_error", "error": "snapshot missing"},
            {"outcome": "not_configured", "error": "Not configured"},
            {"outcome": "server_error", "error": "failed"},
            {"outcome": "resume_error", "error": "failed"},
        ]
        response_statuses = [
            _ptr(invoke("server.response_plan", dict(outcome)), "status") for outcome in outcomes
        ]
        response_ok = invoke("server.response_plan", dict(outcomes[0]))
        response_approval = invoke("server.response_plan", dict(outcomes[1]))
        stream_sse_agent = invoke(
            "server.stream_record",
            {"format": "sse", "event_source": "agent", "data": {"event_type": "delta", "text": "λ"}},
        )
        stream_sse_bus = invoke(
            "server.stream_record",
            {"format": "sse", "event_source": "bus", "data": {"topic": "inventory.updated"}},
        )
        stream_plan_sse = invoke("server.stream_plan", {"format": "sse"})
        stream_plan_ndjson = invoke("server.stream_plan", {"format": "ndjson"})
        not_found_status_path = invoke(
            "server.response_plan",
            {"status": 404, "data": {"path": "/missing"}},
        )
        stream_ndjson = invoke(
            "server.stream_record",
            {"format": "ndjson", "data": {"text": "λ"}},
        )
        stream_keepalive = invoke(
            "server.stream_record",
            {"format": "sse", "data": None, "comment": "keepalive"},
        )
        stream_sse_error = invoke(
            "server.stream_record",
            {"format": "sse", "event_source": "error", "data": {"error": "failed"}},
        )
        stream_ndjson_error = invoke(
            "server.stream_record",
            {"format": "ndjson", "event_source": "error", "data": {"error": "failed"}},
        )
        status_inputs = [
            {"status": 200, "data": {"ok": True}},
            {"status": 202, "data": {"snapshot_id": "s1", "reason": "review", "action": {"tool": "write"}, "resume_url": "/resume/s1"}},
            {"status": 401, "data": {"error": "ignored"}},
            {"status": 400, "data": {"error": "bad"}},
            {"status": 408, "data": {}},
            {"status": 413, "data": {}},
            {"status": 404, "data": {"error": "snapshot missing"}},
            {"status": 500, "data": {"error": "failed"}},
            {"status": 501, "data": {"error": "Not configured"}},
        ]
        status_plans = [invoke("server.response_plan", dict(input_)) for input_ in status_inputs]
        status_path_statuses = [_ptr(plan, "status") for plan in status_plans]
        status_path_bodies = [_ptr(plan, "body") for plan in status_plans]

        def _invalid_enum_error():
            try:
                invoke("server.stream_plan", {"format": "bogus"})
                return None
            except InvokeError as error:
                return error.message

        http_server_policy_results = {
            "bind_default_allowed": _is_ok("server.validate_bind", {"host": "127.0.0.1", "has_auth_token": False}),
            "bind_remote_with_auth_allowed": _is_ok("server.validate_bind", {"host": "0.0.0.0", "has_auth_token": True}),
            "bind_remote_without_auth_rejected": not _is_ok("server.validate_bind", {"host": "0.0.0.0", "has_auth_token": False}),
            "timeout_normalization": {
                "default": _ptr(invoke("server.validate_bind", {}), "request_timeout_seconds"),
                "negative": _ptr(invoke("server.validate_bind", {"request_timeout_seconds": -5.0}), "request_timeout_seconds"),
                "below_minimum": _ptr(invoke("server.validate_bind", {"request_timeout_seconds": 0.05}), "request_timeout_seconds"),
                "normal": _ptr(invoke("server.validate_bind", {"request_timeout_seconds": 1.25}), "request_timeout_seconds"),
            },
            "request_default": norm_val("", None, 0, 1_048_576, "", False),
            "request_authenticated": norm_val("Bearer token", "token", 10, 10, "", False),
            "request_rejected_auth": norm_val("Bearer wrong", "token", 1, 10, "", False),
            "request_rejected_size": norm_val("", None, 11, 10, "", False),
            "request_rejected_framing": norm_val("", None, 0, 10, "gzip, chunked", False),
            "request_chunked": norm_val("", None, 0, 10, "chunked", False),
            "request_conflicting_framing": norm_val("", None, 0, 10, "chunked", True),
            "route_health": norm_route("GET", "/health", ""),
            "route_run": norm_route("POST", "/run", "{\"prompt\":\"hello\"}"),
            "route_stream": norm_route("GET", "/stream?prompt=hello+world&format=ndjson", ""),
            "route_events": norm_route("GET", "/events?topic=agent%2Fdone", ""),
            "route_lookup": norm_route("GET", "/v1/approvals/snap-1", ""),
            "route_resume": norm_route("POST", "/resume/snap-2", "{\"approved\":false,\"feedback\":\"retry\"}"),
            "route_not_found": norm_route("GET", "/missing", ""),
            "invalid_enum_error": _invalid_enum_error(),
            "invalid_route_body_rejected": not _is_ok("server.route", {"method": "POST", "target": "/run", "body": "not-json", "accept": ""}),
            "response_outcome_statuses": response_statuses,
            "response_ok_body": _ptr(response_ok, "body"),
            "response_plan_headers": {"status": _ptr(response_ok, "status"), "reason_phrase": _ptr(response_ok, "reason_phrase"), "content_type": _ptr(response_ok, "content_type"), "connection": _ptr(response_ok, "connection")},
            "approval_response_body": _ptr(response_approval, "body"),
            "stream_sse_agent": _ptr(stream_sse_agent, "record"),
            "stream_sse_bus": _ptr(stream_sse_bus, "record"),
            "stream_plan_sse": stream_plan_sse,
            "stream_plan_ndjson": stream_plan_ndjson,
            "not_found_status_path_body": _ptr(not_found_status_path, "body"),
            "stream_ndjson": _ptr(stream_ndjson, "record"),
            "stream_keepalive": _ptr(stream_keepalive, "record"),
            "stream_sse_error": _ptr(stream_sse_error, "record"),
            "stream_ndjson_error": _ptr(stream_ndjson_error, "record"),
            "response_status_path_statuses": status_path_statuses,
            "response_status_path_bodies": status_path_bodies,
        }

    if kind == "skill_bundle_tool_activation":
        if skill_catalog_handle is not None:
            skill_bundle_results = {"active_skills": _ptr(invoke("skills.active", {"handle": skill_catalog_handle}), "active_skills")}
        else:
            skill_bundle_results = None
    else:
        skill_bundle_results = None

    if is_host_model:
        reqs = list(state.host_model_requests)
        first_messages = _ptr(reqs, 0, "messages")
        first_last_msg = first_messages[-1] if isinstance(first_messages, list) and first_messages else None
        second_messages = _ptr(reqs, 1, "messages")
        second_tool_obs = [
            _ptr(m, "content")
            for m in (second_messages if isinstance(second_messages, list) else [])
            if _ptr(m, "role") == "tool"
        ]
        last_req = reqs[-1] if reqs else None
        last_tools = _ptr(last_req, "tools")

        def _tool_name(t):
            function = _get(t, "function")
            if isinstance(function, dict) and "name" in function:
                return function["name"]
            return _get(t, "name")

        t_names = [_tool_name(t) for t in (last_tools if isinstance(last_tools, list) else [])]
        last_options = _get(last_req, "options")
        host_model_results = {
            "callback_calls": len(reqs),
            "first_message_role": _get(first_last_msg, "role"),
            "first_message_content": _get(first_last_msg, "content"),
            "second_request_tool_observations": second_tool_obs,
            "tool_names": t_names,
            "output_schema": _get(last_req, "output_schema"),
            "options": {"temperature": _get(last_options, "temperature")},
        }
    else:
        host_model_results = None

    if streamed_content is not None:
        final_content = streamed_content
    else:
        final_content = _get(result, "content")

    if kind == "tool_metadata_batch":
        tool_args_out = sorted(state.tool_metadata_arguments)
    else:
        tool_args_out = list(state.tool_arguments)

    if implicit_context_results is not None:
        ic = implicit_context_results
        tool_calls_out = _u64(_ptr(ic, "first_tool_calls")) + _u64(_ptr(ic, "second_tool_calls"))
    else:
        tool_calls_out = _get(result, "tool_calls_count", 0)

    tool_metadata_results = {"max_active_calls": state.tool_metadata_max_active} if kind == "tool_metadata_batch" else None
    # The Rust host's "original error" is the failure it named: the run's error carries its callback id.
    if kind == "tool_errors":
        tool_error_results = globals()["tool_error_results"](
            raised_error,
            state.tool_failure_id,
            raised_callback_id,
            raised_code,
        )
    else:
        tool_error_results = None
    u_error_probe = U_ERROR_PROBES.get(kind)
    u_error_results = u_error_probe() if u_error_probe is not None else None
    # The leftover agent surface: one result object per case kind, the same in every runner.
    leftover_probe = LEFTOVER_PROBES.get(kind)
    leftover_results = leftover_probe() if leftover_probe is not None else None

    def leftover_result(name):
        return leftover_results if kind == name else None

    metric_src = stream_metrics if stream_metrics is not None else result
    prompt_tokens = _get(metric_src, "prompt_tokens", 0)
    completion_tokens = _get(metric_src, "completion_tokens", 0)
    total_tokens = _get(metric_src, "total_tokens", 0)
    total_cost_usd = _get(metric_src, "total_cost_usd", 0)
    trace_id = _get(result, "trace_id")
    verification = _get(metric_src, "verification")
    operation_sequence_results = run_operation_sequence(test_case)
    abi = invoke("abi.schema", {})
    events_out = list(state.events)

    for h in owned_handles:
        try:
            invoke("handle.close", {"handle": h})
        except InvokeError:
            pass

    return {
        "content": final_content,
        "trace_id": trace_id,
        "stream_summary": stream_summary,
        "error": failed,
        "error_message": error_message,
        "events": events_out,
        "tool_arguments": tool_args_out,
        "tool_calls": tool_calls_out,
        "implicit_context_results": implicit_context_results,
        "trace_context_results": trace_context_results,
        "storage_connector_results": storage_connector_results,
        "checkpoint_results": checkpoint_results,
        "tool_metadata_results": tool_metadata_results,
        "tool_error_results": tool_error_results,
        "host_tool_approval_results": u_error_results if kind == "host_tool_approval" else None,
        "stream_pull_results": u_error_results if kind == "stream_pull" else None,
        "cancel_code_results": u_error_results if kind == "cancel_code" else None,
        "host_failure_codes_results": u_error_results if kind == "host_failure_codes" else None,
        "workflow_pending_raise_results": u_error_results if kind == "workflow_pending_raise" else None,
        "event_bus_wait_results": u_error_results if kind == "event_bus_wait" else None,
        "json_numbers_results": u_error_results if kind == "json_numbers" else None,
        "agent_workflows_results": leftover_result("agent_workflows"),
        "agent_resume_claim_results": leftover_result("agent_resume_claim"),
        "agent_stream_policy_results": leftover_result("agent_stream_policy"),
        "agent_sse_results": leftover_result("agent_sse"),
        "agent_sse_forms_results": leftover_result("agent_sse_forms"),
        "agent_history_results": leftover_result("agent_history"),
        "agent_call_forms_results": leftover_result("agent_call_forms"),
        "agent_registration_forms_results": leftover_result("agent_registration_forms"),
        "agent_stream_forms_results": leftover_result("agent_stream_forms"),
        "agent_policy_forms_results": leftover_result("agent_policy_forms"),
        "host_handler_forms_results": leftover_result("host_handler_forms"),
        "callable_requirements_results": leftover_result("callable_requirements"),
        "host_argument_checks_results": leftover_result("host_argument_checks"),
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": total_tokens,
        "total_cost_usd": total_cost_usd,
        "state": state_val,
        "durable_state_results": durable_state_results,
        "context_result_publication": context_result_publication,
        "decision_results": decision_results,
        "otel_resolution": otel_resolution,
        "otel_wrapper_resolution": otel_wrapper_resolution,
        "otel_lifecycle_spans": otel_lifecycle_spans,
        "otel_network_export": otel_network_export,
        "otel_metrics_snapshot": otel_metrics_snapshot,
        "otel_direct_metrics_snapshot": otel_direct_metrics_snapshot,
        "otel_direct_metrics_closed_rejected": otel_direct_metrics_closed_rejected,
        "document_results": document_results,
        "sandbox_web_results": sandbox_web_results,
        "sandbox_kernel_isolation_results": sandbox_kernel_isolation_results,
        "protocol_results": protocol_results,
        "protocol_event_probes": protocol_event_probes,
        "skill_results": skill_results,
        "skill_bundle_results": skill_bundle_results,
        "skill_limit_results": skill_limit_results,
        "prompt_results": prompt_results,
        "data_plane_results": data_plane_results,
        "portable_helper_results": portable_helper_results,
        "operation_sequence_results": operation_sequence_results,
        "abi_validation_probe_results": abi_validation_probe_results,
        "security_results": security_results,
        "plan_results": plan_results,
        "memory_results": memory_results,
        "event_results": event_results,
        "mailbox_a2a_limit_results": mailbox_a2a_limit_results,
        "workflow_results": workflow_results,
        "evaluation_results": evaluation_results,
        "persistence_results": persistence_results,
        "persistence_limit_results": persistence_limit_results,
        "http_server_policy_results": http_server_policy_results,
        "host_model_results": host_model_results,
        "host_subagent_results": state.host_subagent_results,
        "model_config_errors": model_config_errors,
        "verification": verification,
        "abi": abi,
    }


def main():
    try:
        out = run_case()
    except Exception as err:  # Rust: Err(err) -> the message on stderr, exit 1
        print(f"Python conformance runner failed: {getattr(err, 'message', None) or err}", file=sys.stderr)
        sys.exit(1)
    print(json.dumps(out, separators=(",", ":")))


if __name__ == "__main__":
    main()
