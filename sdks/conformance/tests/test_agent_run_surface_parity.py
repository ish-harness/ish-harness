"""Keep every Rust agent.run option reachable from all five SDK surfaces."""

from __future__ import annotations

import json
import re
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]


def _snake_case(value: str) -> str:
    return re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", value).lower()


def _python_parameters(items: list[dict]) -> set[str]:
    signatures = "\n".join(
        item["signature"]
        for item in items
        if item["sdk"] == "python"
        and item["public_path"]
        in {
            "ish.primitives.agent.Agent.__init__",
            "ish.primitives.agent.Agent.run",
        }
    )
    return set(re.findall(r"([A-Za-z_][A-Za-z0-9_]*)\s*:", signatures))


def _sdk_fields(items: list[dict]) -> dict[str, set[str]]:
    fields = {"python": _python_parameters(items), "typescript": set(), "csharp": set(), "java": set(), "go": set()}
    for item in items:
        sdk = item["sdk"]
        path = item["public_path"]
        kind = item["kind"]
        identity = item.get("type_identity", "")
        name = item["name"]
        if sdk == "typescript":
            if path.startswith("ish.AgentOptions.") and kind in ("PropertySignature", "PropertyDeclaration"):
                fields[sdk].add(path.rsplit(".", 1)[-1])
            if path == "ish.Agent.run" and kind == "MethodDeclaration":
                fields[sdk].update(re.findall(r"([A-Za-z_][A-Za-z0-9_]*)\??\s*:", item["signature"]))
        elif sdk == "csharp" and identity == "AgentRunRequest" and kind == "property":
            fields[sdk].add(_snake_case(name))
        elif sdk == "java" and identity == "io.github.ishharness.IshClient$AgentRequest" and kind == "method":
            fields[sdk].add(_snake_case(name))
        elif sdk == "go" and identity == "AgentRunRequest" and kind == "field":
            fields[sdk].add(_snake_case(name))
    return fields


def _aliases() -> dict[str, dict[str, set[str]]]:
    # These are the deliberate idiomatic spellings/adapters. Everything else
    # must be present under the Rust agent.run field name (snake/camel/Pascal).
    return {
        "python": {
            "agent_name": {"name"},
            "system_prompt": {"instructions"},
            "user_prompt": {"prompt"},
            "history": {"existing_history"},
            "blob_table_handle": {"blob_table"},
            "object_table_handle": {"object_table"},
            "persistence_handle": {"persistence"},
            "data_policy_handle": {"data_plane_policy"},
            "secret_masker_handle": {"secret_masker"},
            "skill_catalog_handle": {"skills"},
        },
        "typescript": {
            "agent_name": {"name"},
            "system_prompt": {"instructions"},
            "user_prompt": {"prompt"},
            "skill_catalog_handle": {"skill_catalog"},
        },
        "csharp": {},
        "java": {
            "max_total_tokens": {"max_tokens"},
            "tools": {"tool"},
        },
        "go": {},
    }


def test_every_rust_agent_run_field_is_exposed_by_each_sdk() -> None:
    schema = json.loads(
        (ROOT / "crates/ish-core/schemas/operation-schemas.json").read_text()
    )["operations"]["agent.run"]["request_schema"]["properties"]
    surface = json.loads(
        (ROOT / "sdks/conformance/public-api-surface.json").read_text()
    )["api_items"]
    available = _sdk_fields(surface)
    aliases = _aliases()
    missing: dict[str, list[str]] = {}

    for sdk, names in available.items():
        for rust_field in schema:
            candidates = {rust_field, _snake_case(rust_field)}
            candidates.update(aliases[sdk].get(rust_field, set()))
            if not candidates.intersection(names):
                missing.setdefault(sdk, []).append(rust_field)

    assert not missing, f"Rust agent.run fields missing from SDK APIs: {missing}"
