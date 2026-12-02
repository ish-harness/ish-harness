"""Regression tests for public API inventory mapping validation."""

import hashlib
import importlib.util
import json
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[3]
INVENTORY_PATH = ROOT / "sdks/conformance/public_api_inventory.py"
SPEC = importlib.util.spec_from_file_location("public_api_inventory_gate", INVENTORY_PATH)
assert SPEC is not None and SPEC.loader is not None
inventory = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(inventory)


def _api_id(row: dict) -> str:
    key = "\0".join(
        [row["sdk"], row["module"], "", row["kind"], row["name"], row["signature"]]
    )
    return hashlib.sha256(key.encode()).hexdigest()


def _run_gate(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, row: dict, mapping: dict) -> dict:
    monkeypatch.setattr(inventory, "ROOT", tmp_path)
    monkeypatch.setattr(inventory, "HERE", tmp_path / "sdks/conformance")
    monkeypatch.setattr(inventory, "OUTPUT", tmp_path / "sdks/conformance/public-api-surface.json")
    # main() normally builds SDKs before extracting declarations. These tests
    # provide synthetic extractor rows, so only the build step is bypassed.
    monkeypatch.setattr(inventory, "run", lambda command, cwd=inventory.ROOT: "")
    inventory.HERE.mkdir(parents=True, exist_ok=True)

    for sdk in ("python", "typescript", "csharp", "java", "go"):
        monkeypatch.setattr(inventory, f"{sdk}_surface", lambda sdk=sdk: [row] if sdk == "python" else [])

    (inventory.HERE / "public-api-map.json").write_text(json.dumps({"schema_version": 1, "items": mapping}))
    (inventory.HERE / "capabilities.json").write_text(
        json.dumps(
            {
                "portable_contracts": [{"id": "contract.valid", "cases": ["case.valid"]}],
                "feature_inventory": [{"id": "capability.valid"}],
                "public_api_inventory": {},
            }
        )
    )
    abi_dir = tmp_path / "sdks/c/abi"
    abi_dir.mkdir(parents=True)
    (abi_dir / "operations.json").write_text(json.dumps({"operations": []}))

    inventory.main()
    return json.loads(inventory.OUTPUT.read_text())


def _row(*, include_parameters: bool = True) -> dict:
    row = {
        "sdk": "python",
        "module": "ish.fixture",
        "type": None,
        "name": "sample",
        "signature": "(value)",
        "kind": "function",
    }
    if include_parameters:
        row["parameters"] = [
            {"name": "value", "kind": "POSITIONAL_OR_KEYWORD", "required": True, "default": None}
        ]
    return row


def test_mapping_gate_discards_removed_declarations(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    surface = _run_gate(
        tmp_path,
        monkeypatch,
        _row(),
        {"stale-id": {"classification": "host-specific"}},
    )
    assert surface["complete_mapping"] is False
    assert surface["unmapped_api_item_count"] == 1
    mapping = json.loads((tmp_path / "sdks/conformance/public-api-map.json").read_text())
    assert mapping["items"] == {}


def test_mapping_gate_marks_missing_portable_capability_incomplete(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    row = _row()
    surface = _run_gate(
        tmp_path,
        monkeypatch,
        row,
        {_api_id(row): {"classification": "portable", "rust_capability": "missing", "contract_ids": ["contract.valid"]}},
    )
    assert surface["complete_mapping"] is False
    assert surface["unmapped_api_item_count"] == 1


def test_mapping_gate_marks_absent_portable_contract_refs_incomplete(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    row = _row()
    surface = _run_gate(
        tmp_path,
        monkeypatch,
        row,
        {_api_id(row): {"classification": "portable", "rust_capability": "capability.valid", "contract_ids": []}},
    )
    assert surface["complete_mapping"] is False
    assert surface["unmapped_api_item_count"] == 1


def test_mapping_gate_rejects_unknown_portable_contract(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    row = _row()
    with pytest.raises(RuntimeError, match="unknown contract"):
        _run_gate(
            tmp_path,
            monkeypatch,
            row,
            {
                _api_id(row): {
                    "classification": "portable",
                    "rust_capability": "capability.valid",
                    "contract_ids": ["contract.missing"],
                }
            },
        )


def test_mapping_gate_marks_incomplete_host_specific_metadata(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    row = _row()
    surface = _run_gate(
        tmp_path,
        monkeypatch,
        row,
        {_api_id(row): {"classification": "host-specific", "reason": "fixture", "error_behavior": "error"}},
    )
    assert surface["complete_mapping"] is False
    assert surface["unclassified_item_count"] == 1


def test_mapping_gate_rejects_missing_structured_parameters(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    row = _row(include_parameters=False)
    with pytest.raises(RuntimeError, match="lack structured parameter metadata"):
        _run_gate(tmp_path, monkeypatch, row, {})


def test_checkpoint_controls_are_mapped_to_behavior_contracts() -> None:
    surface = json.loads((ROOT / "sdks/conformance/public-api-surface.json").read_text())
    by_path = {item["public_path"]: item for item in surface["api_items"]}

    portable_paths = (
        "ish.primitives.agent.Agent.run",
        "ish.primitives.agent.Agent.stream",
        "ish.AgentOptions.checkpoint_run_id",
        "ish.AgentOptions.resume_checkpoint",
        "ish.AgentOptions.execution_fingerprint",
        "Ish.Harness.AgentRunRequest.CheckpointRunId",
        "Ish.Harness.AgentRunRequest.ResumeCheckpoint",
        "Ish.Harness.AgentRunRequest.ExecutionFingerprint",
        "ish.AgentRunRequest.CheckpointRunId",
        "ish.AgentRunRequest.ResumeCheckpoint",
        "ish.AgentRunRequest.ExecutionFingerprint",
    )
    for path in portable_paths:
        assert "agent.checkpoint-options" in by_path[path]["mapping"].get("contract_ids", [])

    java_paths = (
        "io.github.ishharness.IshClient.AgentRequest.checkpointRunId",
        "io.github.ishharness.IshClient.AgentRequest.resumeCheckpoint",
        "io.github.ishharness.IshClient.AgentRequest.executionFingerprint",
    )
    for path in java_paths:
        assert "host.agent-checkpoint-adapters" in by_path[path]["mapping"].get("host_contract_ids", [])

    capabilities = json.loads((ROOT / "sdks/conformance/capabilities.json").read_text())
    checkpoint_contract = next(
        contract for contract in capabilities["portable_contracts"]
        if contract["id"] == "agent.checkpoint-options"
    )
    assert set(checkpoint_contract["cases"]) == {
        "agent_checkpoint_resume_requires_run_id",
        "agent_checkpoint_fingerprint_requires_run_id",
        "agent_checkpoint_run_id_rejects_empty",
        "agent_checkpoint_stream_resume_requires_run_id",
        "agent_checkpoint_stream_fingerprint_requires_run_id",
        "agent_checkpoint_stream_run_id_rejects_empty",
    }


def test_approved_action_surface_is_mapped_to_behavior_contracts() -> None:
    surface = json.loads((ROOT / "sdks/conformance/public-api-surface.json").read_text())
    by_path = {item["public_path"]: item for item in surface["api_items"]}
    for path in (
        "ish.primitives.agent.Agent.run",
        "ish.AgentOptions.approved_actions",
        "Ish.Harness.AgentTool.RequiresApproval",
        "ish.AgentRunRequest.ApprovedActions",
        "ish.AgentTool.RequiresApproval",
    ):
        assert "agent.tool-dispatch" in by_path[path]["mapping"].get("contract_ids", [])
    for path in (
        "io.github.ishharness.IshClient.AgentRequest.approvedActions",
        "io.github.ishharness.IshClient.AgentToolOptions.requiresApproval",
    ):
        assert "host.agent-approved-action-adapter" in by_path[path]["mapping"].get("host_contract_ids", [])

    capabilities = json.loads((ROOT / "sdks/conformance/capabilities.json").read_text())
    dispatch_contract = next(
        contract for contract in capabilities["portable_contracts"]
        if contract["id"] == "agent.tool-dispatch"
    )
    assert "agent_approved_action_grants_matching_tool_call" in dispatch_contract["cases"]


def test_persistence_intent_and_step_operations_map_to_shared_rust_contracts() -> None:
    surface = json.loads((ROOT / "sdks/conformance/public-api-surface.json").read_text())
    by_path = {item["public_path"]: item for item in surface["api_items"]}
    capabilities = json.loads((ROOT / "sdks/conformance/capabilities.json").read_text())
    contracts = {contract["id"]: contract for contract in capabilities["portable_contracts"]}
    operations = {
        "persistence.intent.claim_irreversible": {
            "python": "ish.NativeSqliteWalLogger.claim_irreversible_intent",
            "typescript": "ish.PersistenceStore.claimIrreversibleIntent",
            "csharp": "Ish.Harness.PersistenceStore.ClaimIrreversibleIntent",
            "java": "io.github.ishharness.PersistenceStore.claimIrreversibleIntent",
            "go": "ish.PersistenceStore.ClaimIrreversibleIntent",
        },
        "persistence.intent.update": {
            "python": "ish.NativeSqliteWalLogger.update_intent_status",
            "typescript": "ish.PersistenceStore.updateIntentStatus",
            "csharp": "Ish.Harness.PersistenceStore.UpdateIntentStatus",
            "java": "io.github.ishharness.PersistenceStore.updateIntentStatus",
            "go": "ish.PersistenceStore.UpdateIntentStatus",
        },
        "persistence.step.save": {
            "python": "ish.NativeSqliteWalLogger.save_step_snapshot",
            "typescript": "ish.PersistenceStore.saveStep",
            "csharp": "Ish.Harness.PersistenceStore.SaveStep",
            "java": "io.github.ishharness.PersistenceStore.saveStep",
            "go": "ish.PersistenceStore.SaveStep",
        },
    }
    expected_contracts = {
        "persistence.intent.claim_irreversible": "persistence.irreversible-intent-claim",
        "persistence.intent.update": "persistence.irreversible-intent-claim",
        "persistence.step.save": "persistence.data-roundtrip",
    }
    for operation, paths in operations.items():
        for sdk, path in paths.items():
            mapping = by_path[path]["mapping"]
            assert mapping["classification"] == "portable", (sdk, path)
            assert mapping["rust_capability"] == operation, (sdk, path, mapping)
            contract_id = expected_contracts[operation]
            assert contract_id in mapping["contract_ids"], (sdk, path, mapping)
            assert "persistence_irreversible_claim_and_completed_replay" in contracts[
                contract_id
            ]["cases"]


def test_host_model_callback_surface_links_to_differential_contract() -> None:
    base = ROOT / "sdks/conformance"
    surface = json.loads((base / "public-api-surface.json").read_text(encoding="utf-8"))
    mappings = json.loads((base / "public-api-map.json").read_text(encoding="utf-8"))["items"]
    capabilities = json.loads((base / "capabilities.json").read_text(encoding="utf-8"))
    feature = next(
        item for item in capabilities["feature_inventory"]
        if item["id"] == "host.model-provider-callbacks"
    )
    assert feature["cases"] == ["host_model_callback"]
    declarations = [
        item for item in surface["api_items"]
        if "Host-model callback adapter declaration"
        in mappings[item["id"]].get("reason", "")
    ]
    assert len(declarations) >= 5
    assert all(
        feature["id"] in mappings[item["id"]].get("host_contract_ids", [])
        for item in declarations
    )
